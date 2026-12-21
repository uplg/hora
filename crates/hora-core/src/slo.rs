//! Availability SLO arithmetic: error budgets and burn rates.
//!
//! Burn rate is the Google SRE measure: 1x means consuming the error budget
//! exactly as fast as the SLO window replenishes it; 14.4x means a 30-day
//! budget is gone in ~2 days. Alerts pair a long lookback (is the burn
//! sustained?) with a short one (is it still happening *now*?) so a stale
//! spike never pages.
//!
//! Everything here is integer arithmetic - burn rates travel in tenths
//! (144 = 14.4x) and SLO targets in basis points (9990 = 99.9%) - so the
//! results are exact and the config stays `Eq`.

/// Fast-burn threshold in tenths for a window: 2% of the budget consumed in
/// one hour. 144 (14.4x) for the canonical 30-day window.
#[must_use]
pub fn fast_burn_threshold_x10(window_days: u16) -> i64 {
    // 0.02 * days * 24 * 10
    i64::from(window_days) * 24 / 5
}

/// Slow-burn threshold in tenths: 5% of the budget consumed in six hours.
/// 60 (6.0x) for the canonical 30-day window.
#[must_use]
pub fn slow_burn_threshold_x10(window_days: u16) -> i64 {
    // 0.05 * days * 24 / 6 * 10
    i64::from(window_days) * 24 / 12
}

/// The burn rate over a lookback, in tenths: observed down-ratio divided by
/// the budget fraction (`1 - slo`). 0 when there are no checks (no data is
/// not an outage).
#[must_use]
pub fn burn_rate_x10(available: i64, total: i64, slo_basis_points: u32) -> i64 {
    if total <= 0 {
        return 0;
    }
    let down = total.saturating_sub(available).max(0);
    let budget_bp = i64::from(10_000 - slo_basis_points.min(9_999));
    // (down / total) / (budget_bp / 10_000) * 10
    down.saturating_mul(100_000) / (total * budget_bp)
}

/// Minutes of allowed downtime over the whole window for an SLO target.
#[must_use]
pub fn budget_minutes(window_days: u16, slo_basis_points: u32) -> i64 {
    let window_minutes = i64::from(window_days) * 24 * 60;
    window_minutes * i64::from(10_000 - slo_basis_points.min(9_999)) / 10_000
}

/// Estimated downtime minutes already consumed, from the window's check counts
/// and the span actually covered by data (a young monitor has burned little).
#[must_use]
pub fn consumed_minutes(available: i64, total: i64, covered_minutes: i64) -> i64 {
    if total <= 0 {
        return 0;
    }
    let down = total.saturating_sub(available).max(0);
    down.saturating_mul(covered_minutes) / total
}

/// Error-budget minutes left over a full `window_days` window, given the
/// window's check counts: the budget minus the estimated downtime consumed.
/// Negative once the budget is overspent (by that many minutes).
#[must_use]
pub fn remaining_minutes(
    window_days: u16,
    slo_basis_points: u32,
    available: i64,
    total: i64,
) -> i64 {
    let window_minutes = i64::from(window_days) * 24 * 60;
    budget_minutes(window_days, slo_basis_points)
        - consumed_minutes(available, total, window_minutes)
}

/// Seconds of downtime spent over the `window_days` calendar days ending
/// today, from the merged daily counts ([`crate::db::daily_all`], which reach
/// back past the raw checks' retention). Each day spends its share of failed
/// checks over the time it was watched: the whole day, except today (the part
/// gone by) and the first day with data (what its checks amount to). Counted
/// whole, a first failed check on a new monitor spent hours of budget nobody
/// was down. The one computation behind the status page, the digest and the
/// burn alert.
#[must_use]
pub fn spent_secs(
    days: &[crate::db::DayRow],
    window_days: u16,
    interval_secs: u64,
    now: i64,
) -> i64 {
    let day_of =
        |secs| crate::clock::at(secs).map_or_default(|at| at.strftime("%Y-%m-%d").to_string());
    let (cutoff, today) = (day_of(window_start(window_days, now)), day_of(now));
    let interval = i64::try_from(interval_secs).unwrap_or(i64::MAX);
    // ISO dates compare as text.
    let in_window = || days.iter().filter(|row| row.day >= cutoff);
    let first = in_window().map(|row| row.day.as_str()).min();
    let mut spent = 0_i64;
    for row in in_window() {
        let total = row.up + row.down + row.degraded;
        if total <= 0 {
            continue;
        }
        let mut watched = if row.day == today {
            now.rem_euclid(crate::SECONDS_PER_DAY)
        } else {
            crate::SECONDS_PER_DAY
        };
        if first == Some(row.day.as_str()) {
            watched = watched.min(total.saturating_mul(interval));
        }
        spent += row.down.saturating_mul(watched) / total;
    }
    spent
}

/// Seconds of allowed downtime over the whole window: [`budget_minutes`] to
/// the second, as a tight target over a short window allows less than a minute.
#[must_use]
pub fn allowed_secs(window_days: u16, slo_basis_points: u32) -> i64 {
    i64::from(window_days)
        * crate::SECONDS_PER_DAY
        * i64::from(10_000 - slo_basis_points.min(9_999))
        / 10_000
}

/// Error-budget minutes left, [`allowed_secs`] minus [`spent_secs`]: the figure
/// of the status page. Negative once overspent.
#[must_use]
pub fn remaining_from_days(
    days: &[crate::db::DayRow],
    window_days: u16,
    slo_basis_points: u32,
    interval_secs: u64,
    now: i64,
) -> i64 {
    (allowed_secs(window_days, slo_basis_points)
        - spent_secs(days, window_days, interval_secs, now))
    .div_euclid(60)
}

/// The first second of the `window_days` calendar days ending today.
#[must_use]
pub fn window_start(window_days: u16, now: i64) -> i64 {
    let day = crate::SECONDS_PER_DAY;
    (now.div_euclid(day) - (i64::from(window_days) - 1).max(0)) * day
}

/// Estimated seconds until the budget is exhausted at the current burn rate:
/// downtime accrues at `burn × (1 - slo)` seconds per second, so the remaining
/// budget divided by that rate. `None` when the burn is not positive (no
/// exhaustion in sight); `Some(0)` when the budget is already gone.
#[must_use]
pub fn exhausted_in_secs(
    remaining_budget_minutes: i64,
    burn_x10: i64,
    slo_basis_points: u32,
) -> Option<i64> {
    if burn_x10 <= 0 {
        return None;
    }
    if remaining_budget_minutes <= 0 {
        return Some(0);
    }
    let budget_bp = i64::from(10_000 - slo_basis_points.min(9_999));
    // remaining_secs / (burn * budget_fraction)
    Some(
        remaining_budget_minutes.saturating_mul(60 * 10 * 10_000)
            / burn_x10.saturating_mul(budget_bp),
    )
}

/// `"14.4x"` from tenths, for alert messages.
#[must_use]
pub fn format_burn_x10(burn_x10: i64) -> String {
    if burn_x10 % 10 == 0 {
        format!("{}x", burn_x10 / 10)
    } else {
        format!("{}.{}x", burn_x10 / 10, burn_x10 % 10)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thresholds_match_the_sre_book_for_30_days() {
        assert_eq!(fast_burn_threshold_x10(30), 144); // 14.4x
        assert_eq!(slow_burn_threshold_x10(30), 60); // 6.0x
    }

    #[test]
    fn burn_rate_normalises_by_budget() {
        // 99.9% SLO: budget fraction 0.001. Fully down = 1000x burn.
        assert_eq!(burn_rate_x10(0, 60, 9990), 10_000);
        // 10% down at 99.9% = 100x.
        assert_eq!(burn_rate_x10(54, 60, 9990), 1000);
        // No checks or all up: zero.
        assert_eq!(burn_rate_x10(0, 0, 9990), 0);
        assert_eq!(burn_rate_x10(60, 60, 9990), 0);
    }

    #[test]
    fn budget_and_consumption_in_minutes() {
        // 99.9% over 30d = 43.2 minutes, truncated to 43.
        assert_eq!(budget_minutes(30, 9990), 43);
        // 99% over 30d = 432 minutes.
        assert_eq!(budget_minutes(30, 9900), 432);
        // 1% of checks down across 30 covered days = 432 minutes down.
        assert_eq!(consumed_minutes(9900, 10_000, 30 * 1440), 432);
        assert_eq!(consumed_minutes(0, 0, 30 * 1440), 0);
    }

    #[test]
    fn remaining_budget_goes_negative_when_overspent() {
        // 99% over 30d: 432 minutes of budget.
        assert_eq!(remaining_minutes(30, 9900, 0, 0), 432);
        // 0.5% down consumes 216 of them.
        assert_eq!(remaining_minutes(30, 9900, 9950, 10_000), 216);
        // 2% down is 864 minutes: 432 over.
        assert_eq!(remaining_minutes(30, 9900, 9800, 10_000), -432);
    }

    /// Two hours old, a check a minute, twelve of them failed: twelve minutes
    /// spent out of 43, not a tenth of a day.
    #[test]
    fn a_young_monitor_spends_the_time_it_was_down() {
        let now = 20_000 * crate::SECONDS_PER_DAY + 7_200;
        let row = |secs: i64, up, down| crate::db::DayRow {
            day: crate::clock::at(secs)
                .unwrap()
                .strftime("%Y-%m-%d")
                .to_string(),
            up,
            down,
            degraded: 0,
        };
        let days = [row(now, 108, 12)];
        assert_eq!(spent_secs(&days, 30, 60, now), 720);
        assert_eq!(remaining_from_days(&days, 30, 9990, 60, now), 31);
        // An older day counts whole, one before the window not at all.
        let days = [
            row(now - 40 * crate::SECONDS_PER_DAY, 0, 1440),
            row(now - 2 * crate::SECONDS_PER_DAY, 1440, 0),
            row(now - crate::SECONDS_PER_DAY, 1430, 10),
        ];
        assert_eq!(spent_secs(&days, 30, 60, now), 600);
    }

    #[test]
    fn exhaustion_estimates() {
        // 20 minutes left at 14.4x on 99.9%: 1200s / 0.0144 ≈ 23h09.
        assert_eq!(exhausted_in_secs(20, 144, 9990), Some(83_333));
        // Already exhausted / not burning.
        assert_eq!(exhausted_in_secs(0, 144, 9990), Some(0));
        assert_eq!(exhausted_in_secs(20, 0, 9990), None);
    }

    #[test]
    fn burn_formats_in_tenths() {
        assert_eq!(format_burn_x10(144), "14.4x");
        assert_eq!(format_burn_x10(60), "6x");
        assert_eq!(format_burn_x10(10_000), "1000x");
    }
}
