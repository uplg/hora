//! One monitor's card: its view built from the batched data, its vantage and
//! topology context, the error-budget line, and the group sections.

use std::collections::HashMap;
use std::sync::Arc;

use hora_core::config::Monitor;
use hora_core::db::{self, DayRow, Latest, Point};
use hora_core::status::MonitorState;
use hora_core::{SECONDS_PER_DAY, slo, topology};

use super::status::{
    BudgetState, build_bar, cert_days_left, cert_label, cert_state_for, iso, slo_state,
};
use super::view::{GroupView, MonitorView, VantageView};
use super::{Percentiles, SummaryCtx};

use crate::layout::minutes;
use crate::visibility::Visibility;

/// The pre-fetched batch maps a monitor's view is assembled from, keyed by
/// monitor id. Grouped so [`build_monitor_view`] stays a small, pure function.
pub(crate) struct MonitorData<'a> {
    pub(super) recent: &'a HashMap<String, Vec<Latest>>,
    /// Every monitor's current status, for the topology walk.
    pub(super) statuses: &'a HashMap<String, MonitorState>,
    pub(super) availability: &'a HashMap<String, (i64, i64)>,
    pub(super) daily: &'a HashMap<String, Vec<DayRow>>,
    pub(super) percentiles: &'a HashMap<String, Percentiles>,
    pub(super) sparklines: &'a HashMap<String, Vec<Point>>,
    pub(super) certs: &'a HashMap<String, i64>,
    /// Each monitor's open incident and last finished one.
    pub(super) marks: &'a HashMap<String, db::IncidentMarks>,
    /// Every maintenance window (the config's, the planned ones), to mark
    /// the days they touched.
    pub(super) maintenance: &'a [hora_core::planned::Window],
    /// The peers' view of shared targets, from the daemon's vantage poller.
    pub(super) vantage: &'a HashMap<String, Vec<hora_core::mesh::vantage::PeerVantage>>,
}

/// The first and the last day a window touches (UTC). Its end is the instant
/// it is over: one that ends at midnight does not touch the day that begins.
pub(crate) fn window_days(
    window: &hora_core::planned::Window,
) -> (jiff::civil::Date, jiff::civil::Date) {
    let last = hora_core::clock::shift(window.end, -1).max(window.start);
    (
        hora_core::clock::date(window.start),
        hora_core::clock::date(last),
    )
}

/// Mark the bar's days a maintenance window covering `id` touched (the
/// windows stay in the config, and a year in the database, after they end:
/// past ones show too).
fn mark_maintenance(
    bar: &mut [super::view::DayCell],
    windows: &[hora_core::planned::Window],
    id: &str,
) {
    for window in windows.iter().filter(|window| window.covers(id)) {
        let (first, last) = window_days(window);
        // ISO dates compare as strings.
        let (first, last) = (first.to_string(), last.to_string());
        for cell in bar
            .iter_mut()
            .filter(|cell| cell.date >= first && cell.date <= last)
        {
            cell.maint = true;
        }
    }
}

/// Availability over the bar's days: up or slow checks over all of them.
fn long_uptime(daily: &[DayRow], bar: &[super::view::DayCell]) -> Option<i64> {
    let first = bar.first()?.date.as_str();
    let (available, total) = daily.iter().filter(|row| row.day.as_str() >= first).fold(
        (0_i64, 0_i64),
        |(available, total), row| {
            (
                available + row.up + row.degraded,
                total + row.up + row.down + row.degraded,
            )
        },
    );
    hora_core::fmt::permille_of(available, total)
}

/// Build a monitor's view from the pre-fetched batch maps. Pure: a monitor with
/// no data simply renders an empty ("no data yet") card.
pub(crate) fn build_monitor_view(
    monitor: &Monitor,
    ctx: &SummaryCtx,
    data: &MonitorData,
    all_monitors: &[Monitor],
    visibility: &Visibility<'_>,
) -> MonitorView {
    let recent = data.recent.get(&monitor.id).map_or_default(Vec::as_slice);
    let status = ctx.status_of(monitor, data.recent, data.marks);

    let uptime_permille = data
        .availability
        .get(&monitor.id)
        .and_then(|&(available, total)| hora_core::fmt::permille_of(available, total));

    let daily = data.daily.get(&monitor.id).map_or_default(Vec::as_slice);
    let mut bar = build_bar(daily, ctx.now, ctx.history_days);
    mark_maintenance(&mut bar, data.maintenance, &monitor.id);
    let uptime_long_permille = long_uptime(daily, &bar);

    // Kept as points, not drawn: only the monitor's own page shows the
    // chart, so it is drawn there, for the one monitor asked for.
    let spark: Arc<[Point]> = data.sparklines.get(&monitor.id).map_or_else(
        || Arc::from(Vec::new()),
        |points| Arc::from(points.as_slice()),
    );
    let pct = data.percentiles.get(&monitor.id).copied();
    let slo_state = slo_state(monitor.slo_latency_ms, pct.map(|p| p.p95));

    let cert_secs_left = data
        .certs
        .get(&monitor.id)
        .map(|&not_after| not_after - ctx.timestamp);

    let latest = recent.first();
    let (cause, impacted) = if status == MonitorState::Down {
        topology_context(monitor, data.statuses, all_monitors, visibility)
    } else {
        (None, Vec::new())
    };
    let budget = budget_view(monitor, ctx, daily);

    MonitorView {
        id: monitor.id.clone(),
        name: monitor.name.clone(),
        status,
        last_latency_ms: latest.and_then(|l| l.latency_ms),
        // The stored reason carries operator detail (body snippets, DNS
        // answers); an audience without detail gets the safe category instead.
        last_error: latest.and_then(|l| l.error.as_deref()).map(|reason| {
            if visibility.detailed(&monitor.id) {
                reason.to_owned()
            } else {
                hora_core::probe::public_reason(latest.and_then(|l| l.reason), reason).to_owned()
            }
        }),
        last_reason: latest.and_then(|l| l.reason),
        last_checked: latest.and_then(|l| iso(l.time)),
        uptime_permille,
        uptime_label: uptime_permille.map(hora_core::fmt::permille),
        p50_ms: pct.map(|p| p.p50),
        p95_ms: pct.map(|p| p.p95),
        p99_ms: pct.map(|p| p.p99),
        slo_latency_ms: monitor.slo_latency_ms,
        slo_state,
        slo_uptime_pct: monitor.slo_uptime.map(|bp| f64::from(bp) / 100.0),
        budget_minutes_total: budget.as_ref().map(|b| b.total),
        budget_minutes_left: budget.as_ref().map(|b| b.left),
        budget_label: budget.as_ref().map(|b| b.label.clone()),
        budget_title: budget.as_ref().map_or_default(|b| b.title.clone()),
        budget_state: budget.as_ref().map_or(BudgetState::None, |b| b.state),
        maintenance: None,
        slow_over_ms: monitor.degraded_over_ms,
        down_since: (status == MonitorState::Down)
            .then(|| {
                data.marks
                    .get(&monitor.id)
                    .and_then(|marks| marks.open_since)
            })
            .flatten(),
        marks: data.marks.get(&monitor.id).copied().unwrap_or_default(),
        uptime_long_permille,
        cert_days: cert_secs_left.map(cert_days_left),
        cert_secs_left,
        cert_label: cert_secs_left.map(cert_label),
        cert_state: cert_state_for(cert_secs_left, ctx.cert_threshold),
        bar: bar.into(),
        spark,
        group: monitor.group.clone(),
        cause,
        impacted,
        vantages: vantage_views(data.vantage, monitor),
    }
}

/// The per-vantage line of a card: each peer's view of this target, with a
/// pre-formatted label ("Hora B: 220 ms", "Hora C: down"). A peer is one
/// place however many of its monitors watch the target: its worst view
/// stands for it, so "2 of 3 places" counts places.
fn vantage_views(
    map: &HashMap<String, Vec<hora_core::mesh::vantage::PeerVantage>>,
    monitor: &Monitor,
) -> Vec<VantageView> {
    let rank = |status: MonitorState| match status {
        MonitorState::Unknown => 0,
        MonitorState::Up => 1,
        MonitorState::Degraded => 2,
        MonitorState::Down => 3,
    };
    let mut places: Vec<hora_core::mesh::vantage::PeerVantage> = Vec::new();
    for view in hora_core::mesh::vantage::for_monitor(map, monitor) {
        match places.iter_mut().find(|place| place.peer == view.peer) {
            Some(place) if rank(view.status) > rank(place.status) => *place = view,
            Some(_) => {}
            None => places.push(view),
        }
    }
    places
        .into_iter()
        .map(|view| {
            let label = match (view.status.as_str(), view.p50_ms) {
                ("up" | "degraded", Some(ms)) => format!("{}: {ms} ms", view.peer),
                (status, _) => format!("{}: {status}", view.peer),
            };
            VantageView {
                peer: view.peer,
                status: view.status,
                p50_ms: view.p50_ms,
                label,
            }
        })
        .collect()
}

/// Compute topology annotation for a down monitor: the nearest down upstream
/// name (`cause`) or the list of impacted dependent names. Only monitors the
/// audience may see are named - a private upstream/dependent must not leak its
/// name through a card's annotation. The graph is still walked in full, so a
/// nameable down ancestor further up is still named.
pub(super) fn topology_context(
    monitor: &Monitor,
    statuses: &HashMap<String, MonitorState>,
    all_monitors: &[Monitor],
    visibility: &Visibility<'_>,
) -> (Option<String>, Vec<String>) {
    let nameable = |id: &str| visibility.can_name(id);

    let upstreams = topology::transitive_upstreams(all_monitors, &monitor.id);
    for up_id in &upstreams {
        if statuses.get(*up_id).copied() == Some(MonitorState::Down)
            && nameable(up_id)
            && let Some(name) = topology::monitor_name(all_monitors, up_id)
        {
            return (Some(name.to_owned()), Vec::new());
        }
    }

    let dependents = topology::transitive_dependents(all_monitors, &monitor.id);
    let impacted: Vec<String> = dependents
        .iter()
        .filter(|dep_id| nameable(dep_id))
        .filter_map(|dep_id| topology::monitor_name(all_monitors, dep_id).map(String::from))
        .collect();

    (None, impacted)
}

/// Group monitors by their `group` field. Groups appear in config order;
/// ungrouped monitors (no `group`) appear last under an empty-string key.
pub(super) fn build_groups(
    monitors: &[Arc<MonitorView>],
    config_monitors: &[Monitor],
) -> Vec<GroupView> {
    use std::collections::BTreeMap;

    let mut group_order: Vec<String> = Vec::new();
    let mut seen_groups: std::collections::HashSet<String> = std::collections::HashSet::new();
    for monitor in config_monitors {
        if let Some(group) = &monitor.group
            && seen_groups.insert(group.clone())
        {
            group_order.push(group.clone());
        }
    }
    // Ungrouped monitors (empty key) always render last, after every named group
    // (otherwise a headerless card could appear above the first group's header).
    group_order.push(String::new());

    let mut grouped: BTreeMap<String, Vec<Arc<MonitorView>>> = BTreeMap::new();
    for monitor in monitors {
        let key = monitor.group.clone().unwrap_or_default();
        grouped.entry(key).or_default().push(Arc::clone(monitor));
    }

    let mut groups = Vec::new();
    for key in &group_order {
        if let Some(mons) = grouped.remove(key) {
            groups.push(GroupView {
                name: key.clone(),
                ids: mons.iter().map(|view| view.id.clone()).collect(),
                monitors: mons,
            });
        }
    }
    groups
}

/// Error-budget figures for a monitor with an availability SLO.
struct BudgetView {
    total: i64,
    left: i64,
    label: String,
    title: String,
    state: BudgetState,
}

/// Compute the error budget over the monitor's SLO window from the merged
/// daily rows (which extend beyond raw retention thanks to the aggregates):
/// each day spends its share of failed checks over the time it was watched.
/// That is the whole day, except today (the part gone by) and the monitor's
/// first day with data (what its checks amount to): counted whole, a first
/// failed check on a new monitor spent hours of budget nobody was down.
fn budget_view(monitor: &Monitor, ctx: &SummaryCtx, daily: &[DayRow]) -> Option<BudgetView> {
    let slo_bp = monitor.slo_uptime?;
    let window = monitor.slo_window_days();
    // The window is `window` calendar days ending today, so its first day is
    // `window - 1` days back: counting from `window` days back summed one day
    // more than the budget and the coverage are sized for.
    let cutoff = hora_core::clock::shift_days(ctx.now, -i64::from(window).saturating_sub(1))
        .strftime("%Y-%m-%d")
        .to_string();
    let today = hora_core::clock::date(ctx.now).to_string();
    let first = daily.iter().map(|row| row.day.as_str()).min();
    let interval = i64::try_from(monitor.interval_secs).unwrap_or(i64::MAX);
    let mut spent = 0_i64;
    // ISO dates compare lexicographically, so a string cutoff suffices.
    for row in daily.iter().filter(|row| row.day >= cutoff) {
        let total = row.up + row.down + row.degraded;
        if total <= 0 {
            continue;
        }
        let mut watched = if row.day == today {
            ctx.timestamp.rem_euclid(SECONDS_PER_DAY)
        } else {
            SECONDS_PER_DAY
        };
        if first == Some(row.day.as_str()) {
            watched = watched.min(total.saturating_mul(interval));
        }
        spent += row.down.saturating_mul(watched) / total;
    }
    let budget_total = slo::budget_minutes(window, slo_bp);
    // The state goes by the second: a tight target over a short window allows
    // less than a minute, which is not a budget already spent.
    let allowed =
        i64::from(window) * SECONDS_PER_DAY * i64::from(10_000 - slo_bp.min(9_999)) / 10_000;
    let left_secs = allowed - spent;
    let left = left_secs.max(0) / 60;
    let state = if left_secs < 0 {
        BudgetState::Breached
    } else if left_secs.saturating_mul(4) <= allowed {
        BudgetState::Low
    } else {
        BudgetState::Met
    };
    Some(BudgetView {
        total: budget_total,
        left,
        label: format!("budget {}", minutes(left)),
        title: format!(
            "error budget: {} of {} left ({} % over {window} d)",
            minutes(left),
            minutes(budget_total),
            format_slo_pct(slo_bp),
        ),
        state,
    })
}

/// Basis points back to a percent string without trailing zeros: 9990 → "99.9".
pub(super) fn format_slo_pct(basis_points: u32) -> String {
    if basis_points.is_multiple_of(100) {
        format!("{}", basis_points / 100)
    } else if basis_points.is_multiple_of(10) {
        format!("{}.{}", basis_points / 100, (basis_points % 100) / 10)
    } else {
        format!("{}.{:02}", basis_points / 100, basis_points % 100)
    }
}

#[cfg(test)]
mod tests {
    use hora_core::db::DayRow;

    use super::super::SummaryCtx;
    use super::super::status::BudgetState;
    use super::{MonitorState, budget_view, vantage_views, window_days};

    fn day(now: jiff::Timestamp, days_ago: i64, up: i64, down: i64) -> DayRow {
        DayRow {
            day: hora_core::clock::shift_days(now, -days_ago)
                .strftime("%Y-%m-%d")
                .to_string(),
            up,
            down,
            degraded: 0,
        }
    }

    /// A 7-day window is today and the six days before it. The day seven days
    /// back used to be summed too (eight days of checks against a seven-day
    /// budget and coverage), so an outage that had left the window still
    /// spent the budget.
    #[test]
    fn the_budget_window_is_exactly_its_days() {
        let config = hora_core::config::parse(
            "[page]\n[server]\n[[monitors]]\nid = \"web\"\nname = \"Web\"\n\
             target = \"https://example.com\"\ninterval_secs = 60\n\
             slo_uptime = 99\nslo_window_days = 7\n",
        )
        .expect("config");
        let monitor = &config.monitors[0];
        let now = hora_core::clock::at(1_780_000_000).expect("date");
        let ctx = SummaryCtx {
            now,
            timestamp: now.as_second(),
            alerts: hora_core::config::Alerts::default(),
            cert_threshold: 14,
            history_days: 90,
        };
        // 1 % of 7 days.
        let whole = 7 * 1440 / 100;

        // Seven clean days in the window, and a day-long outage just out of it.
        let mut daily: Vec<DayRow> = (0..7).map(|ago| day(now, ago, 1440, 0)).collect();
        daily.push(day(now, 7, 0, 1440));
        let budget = budget_view(monitor, &ctx, &daily).expect("an SLO is set");
        assert_eq!(budget.total, whole);
        assert_eq!(budget.left, whole, "a day out of the window spent budget");
        assert_eq!(budget.state, BudgetState::Met);

        // The same outage on the window's first day counts.
        let mut daily: Vec<DayRow> = (0..6).map(|ago| day(now, ago, 1440, 0)).collect();
        daily.push(day(now, 6, 0, 1440));
        let budget = budget_view(monitor, &ctx, &daily).expect("an SLO is set");
        assert_eq!(budget.left, 0);
        assert_eq!(budget.state, BudgetState::Breached);
    }

    fn slo_monitor(slo: &str, window_days: u16) -> hora_core::config::Config {
        hora_core::config::parse(&format!(
            "[page]\n[server]\n[[monitors]]\nid = \"web\"\nname = \"Web\"\n\
             target = \"https://example.com\"\ninterval_secs = 60\n\
             slo_uptime = {slo}\nslo_window_days = {window_days}\n"
        ))
        .expect("config")
    }

    /// One failed check out of the first two: a minute, not half a day.
    #[test]
    fn a_new_monitor_spends_what_was_watched() {
        let config = slo_monitor("99", 30);
        // 13:46 UTC.
        let now = hora_core::clock::at(1_780_062_400).expect("date");
        let ctx = SummaryCtx {
            now,
            timestamp: now.as_second(),
            alerts: hora_core::config::Alerts::default(),
            cert_threshold: 14,
            history_days: 90,
        };
        let budget =
            budget_view(&config.monitors[0], &ctx, &[day(now, 0, 1, 1)]).expect("an SLO is set");
        assert_eq!(budget.left, budget.total - 1);
        // An older monitor's day so far: half its checks are half the time
        // gone by, not half of 24 hours.
        let gone = now.as_second() % 86_400;
        let budget = budget_view(
            &config.monitors[0],
            &ctx,
            &[day(now, 1, 1440, 0), day(now, 0, 400, 400)],
        )
        .expect("an SLO is set");
        assert_eq!(budget.left, (budget.total * 60 - gone / 2) / 60);
    }

    /// 99.99 % over a day allows under nine seconds: zero whole minutes, and
    /// yet nothing is breached until something fails.
    #[test]
    fn a_budget_under_a_minute_is_not_breached_from_the_start() {
        let config = slo_monitor("99.99", 1);
        let now = hora_core::clock::at(1_780_062_400).expect("date");
        let ctx = SummaryCtx {
            now,
            timestamp: now.as_second(),
            alerts: hora_core::config::Alerts::default(),
            cert_threshold: 14,
            history_days: 90,
        };
        let state = |up, down| {
            budget_view(&config.monitors[0], &ctx, &[day(now, 0, up, down)])
                .expect("an SLO is set")
                .state
        };
        assert_eq!(state(700, 0), BudgetState::Met);
        assert_eq!(state(700, 1), BudgetState::Breached);
    }

    /// A window that ends at midnight is over when the day begins.
    #[test]
    fn a_window_ending_at_midnight_leaves_the_next_day_alone() {
        let window = |start: &str, end: &str| {
            let config = hora_core::config::parse(&format!(
                "[page]\n[server]\n[[monitors]]\nid = \"web\"\nname = \"Web\"\n\
                 target = \"https://example.com\"\ninterval_secs = 60\n\
                 [[maintenance]]\ntitle = \"w\"\nstart = \"{start}\"\nend = \"{end}\"\n"
            ))
            .expect("config");
            let schedule = hora_core::planned::Schedule::merged(&config, &[], 0, i64::MAX);
            let (first, last) = window_days(&schedule.windows()[0]);
            (first.to_string(), last.to_string())
        };
        let days = |first: &str, last: &str| (first.to_owned(), last.to_owned());
        assert_eq!(
            window("2026-05-01T22:00:00Z", "2026-05-02T00:00:00Z"),
            days("2026-05-01", "2026-05-01")
        );
        assert_eq!(
            window("2026-05-01T22:00:00Z", "2026-05-02T00:00:01Z"),
            days("2026-05-01", "2026-05-02")
        );
    }

    /// A peer with two monitors on one target is one place, and its worst
    /// view is the one shown.
    #[test]
    fn a_peer_is_one_place_however_many_monitors_it_has() {
        let config = slo_monitor("99", 30);
        let view = |peer: &str, status, p50_ms| hora_core::mesh::vantage::PeerVantage {
            peer: peer.to_owned(),
            status,
            p50_ms,
        };
        let map = std::collections::HashMap::from([(
            "http|https://example.com".to_owned(),
            vec![
                view("Paris", MonitorState::Up, Some(80)),
                view("Oslo", MonitorState::Up, Some(30)),
                view("Paris", MonitorState::Down, None),
            ],
        )]);
        let seen: Vec<(String, MonitorState)> = vantage_views(&map, &config.monitors[0])
            .into_iter()
            .map(|view| (view.peer, view.status))
            .collect();
        assert_eq!(
            seen,
            [
                ("Paris".to_owned(), MonitorState::Down),
                ("Oslo".to_owned(), MonitorState::Up)
            ]
        );
    }
}
