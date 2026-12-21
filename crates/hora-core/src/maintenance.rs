//! Background maintenance: the periodic task that keeps the database within its
//! retention (see [`crate::db`] for the pruning itself).

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::watch;

use crate::config::Config;
use crate::db::{Store, prune, roll_up_recent};

const PRUNE_INTERVAL: Duration = Duration::from_hours(6);
/// How long after startup the first prune tick runs. Boot is already the
/// busiest write window (every monitor's first probe, the cert sweep, possibly
/// a schema migration); maintenance can wait until the burst has settled.
const PRUNE_STARTUP_DELAY: Duration = Duration::from_mins(5);
/// How often ended hours are rolled up between prunes. The status page reads
/// ended hours from the roll-ups and only the raw rows above the newest one,
/// so the frontier must trail the clock by about an hour, not a prune
/// interval. A tick with no newly ended hour is one indexed `MAX(hour)`.
const ROLLUP_INTERVAL: Duration = Duration::from_mins(5);
/// How soon a prune tick that ran out of its budget (a retention backlog)
/// comes back for the rest. The roll-ups get their turn in between.
const PRUNE_CATCH_UP_DELAY: Duration = Duration::from_mins(5);

/// How far the wall clock may move away from the time that passed before it
/// counts as set forward, and how long nothing is pruned then: a clock that
/// leaps months ahead, if only for minutes, would erase the raw checks.
const CLOCK_LEAP_SECS: i64 = 3600;
const PRUNE_AFTER_LEAP: Duration = Duration::from_hours(1);

/// Tells a clock set forward while Hora runs.
struct ClockWatch {
    wall: i64,
    at: tokio::time::Instant,
    leapt: Option<tokio::time::Instant>,
}

impl ClockWatch {
    fn new(wall: i64) -> Self {
        Self {
            wall,
            at: tokio::time::Instant::now(),
            leapt: None,
        }
    }

    /// Whether the clock reads as it should at `wall`, and has for a while.
    fn steady(&mut self, wall: i64) -> bool {
        let passed = i64::try_from(self.at.elapsed().as_secs()).unwrap_or(i64::MAX);
        let ahead = wall.saturating_sub(self.wall).saturating_sub(passed);
        if ahead >= CLOCK_LEAP_SECS {
            self.leapt = Some(tokio::time::Instant::now());
        } else if ahead <= -CLOCK_LEAP_SECS {
            // Set back, to the right time in all likelihood.
            self.leapt = None;
        }
        (self.wall, self.at) = (wall, tokio::time::Instant::now());
        self.leapt.is_none_or(|at| at.elapsed() >= PRUNE_AFTER_LEAP)
    }
}

/// Background task: periodically prune each monitor's history to its retention,
/// and drop any data left behind by monitors removed from the config (after a
/// grace period, see `db::retention::delete_orphans`); in between, roll the
/// ended hours up every few minutes (from startup on: after an upgrade or a
/// downtime the status page reads raw rows until the roll-ups catch up). A
/// shutdown signal lets it stop between ticks instead of being aborted.
#[must_use]
pub fn spawn_pruner(
    store: &Store,
    config: watch::Receiver<Arc<Config>>,
    mut shutdown: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    let store = store.clone();
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval_at(
            tokio::time::Instant::now() + PRUNE_STARTUP_DELAY,
            PRUNE_INTERVAL,
        );
        let mut rollup = tokio::time::interval(ROLLUP_INTERVAL);
        rollup.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut clock = ClockWatch::new(jiff::Timestamp::now().as_second());
        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    if !clock.steady(jiff::Timestamp::now().as_second()) {
                        tracing::warn!("the clock leapt forward: nothing is pruned for an hour");
                        ticker.reset_after(PRUNE_AFTER_LEAP);
                        continue;
                    }
                    let config = config.borrow().clone();
                    // Each sliced DELETE is its own statement, so dropping the
                    // prune between two of them on shutdown loses nothing.
                    let finished = tokio::select! {
                        result = prune(&store, &config) => result,
                        _ = shutdown.changed() => break,
                    };
                    match finished {
                        Ok(true) => {}
                        Ok(false) => {
                            tracing::info!(
                                "retention backlog: more history to prune, continuing in {} min",
                                PRUNE_CATCH_UP_DELAY.as_secs() / 60
                            );
                            ticker.reset_after(PRUNE_CATCH_UP_DELAY);
                        }
                        Err(err) => tracing::warn!("pruning failed: {err}"),
                    }
                }
                _ = rollup.tick() => {
                    let now = jiff::Timestamp::now().as_second();
                    clock.steady(now);
                    if let Err(err) = roll_up_recent(&store, now).await {
                        tracing::warn!("hourly roll-up failed: {err}");
                    }
                }
                _ = shutdown.changed() => break,
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_clock_that_leaps_ahead_holds_the_prune_back() {
        let mut clock = ClockWatch::new(1_000);
        tokio::time::advance(Duration::from_mins(5)).await;
        assert!(clock.steady(1_300));
        // Months ahead, then right again.
        assert!(!clock.steady(10_000_000));
        assert!(!clock.steady(10_000_001));
        assert!(clock.steady(1_301), "set back");
        // Ahead for good: a board that booted without its clock.
        assert!(!clock.steady(10_000_000));
        tokio::time::advance(PRUNE_AFTER_LEAP).await;
        assert!(clock.steady(10_003_600));
    }
}
