//! The scheduler: one independent probing loop per monitor, plus alert state.

mod push;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use crate::db::Store;
use reqwest::Client;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tracing::{error, info, warn};

use crate::alert_once::{self, Watch};
use crate::coalesce::{AlertMsg, BurnAlert, DegradedAlert, DownAlert, RecoveredAlert, ResumedDown};
use crate::config::{Config, Monitor, MonitorKind, NetworkProbe};
use crate::connectivity::Connectivity;
use crate::probe::Outcome;
use crate::status::MonitorState;
use crate::topology;
use crate::{db, heartbeat, probe, self_check, slo};

/// The level a monitor (or watched peer) was most recently alerted at, so we
/// never re-alert the same state and can detect transitions (escalation,
/// recovery).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum AlertLevel {
    #[default]
    Healthy,
    Degraded,
    Down,
    /// Peer watches only: down locally but a witness still sees the peer, a
    /// partition reported once as a link-degraded event, not an outage.
    Partition,
}

/// Edge-triggered burn-rate alert state: each severity fires once when its
/// window pair first exceeds the threshold and re-arms when the long window
/// cools back down.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct BurnAlerts {
    fast: bool,
    slow: bool,
    /// When the last one was sent, or last looked up as delivered (unix
    /// seconds): one no channel took is sent again (see [`REANNOUNCE_SECS`]).
    checked: Option<i64>,
}

impl BurnAlerts {
    fn any(self) -> bool {
        self.fast || self.slow
    }
}

/// The anti-flap alert state machine, shared by monitor loops and peer
/// watches: consecutive-failure counters against the threshold, plus the level
/// last announced. Pure (no I/O), so the transitions are unit-testable; the
/// callers perform the side effect and then record the new [`AlertLevel`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct AlertState {
    pub(crate) level: AlertLevel,
    consecutive_down: u32,
    consecutive_degraded: u32,
    burn: BurnAlerts,
    /// The current down was announced as local-only (every peer that
    /// answered saw the target up): when the peers were last asked, unix
    /// seconds. They are asked again every [`LOCAL_ONLY_REASK_SECS`] while
    /// the down lasts, until they confirm it.
    local_only_asked: Option<i64>,
    /// The announced outage ended (an up tick closed its incident) while the
    /// level stayed [`AlertLevel::Down`]: the monitor was muted, or only
    /// degraded and not yet confirmed so. A later confirmed down is then a
    /// new outage and is announced, instead of passing for the old one.
    rearmed: bool,
    /// The current down was handed to the channels at this time (unix
    /// seconds), or its incident last looked at: that is done again every
    /// [`REANNOUNCE_SECS`] while the outage lasts, and the down sent again if
    /// no channel has taken it. Never given up: a down folded into its cause
    /// is announced later, and a database that could not be read once may be
    /// the next time.
    announce_checked: Option<i64>,
    /// The current down was last sent - confirmed, sent again, or reminded
    /// of - at this time (unix seconds): the clock of the reminders
    /// (`repeat_alert_secs`). Kept in the database too, so a restart
    /// neither repeats a reminder nor forgets one is due.
    reminded: Option<i64>,
    /// The announced outage that ended without its recovery being sent yet
    /// (muted, or degraded since): its incident, which knows who is owed it.
    ended: Option<i64>,
    /// The last recovery sent, until every channel owed it has taken it.
    recovery: Option<OwedRecovery>,
    /// A degraded alert was sent since the monitor was last healthy: its
    /// recovery is due whatever became of a down in between.
    degraded_said: bool,
    /// Like [`Self::announce_checked`], for the degraded alert.
    degraded_checked: Option<i64>,
}

/// A recovery some channel may still not have taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct OwedRecovery {
    incident: i64,
    /// When it was first sent, and last looked at (unix seconds).
    since: i64,
    checked: i64,
}

impl OwedRecovery {
    /// What a restart has to know of it: the incident, and since when.
    fn first_sent(self) -> (i64, i64) {
        (self.incident, self.since)
    }
}

/// How long a recovery is sent again to the channels that refused it.
const RECOVERY_RETRY_SECS: i64 = crate::SECONDS_PER_DAY;

/// How often the peers are asked again about a local-only down.
const LOCAL_ONLY_REASK_SECS: i64 = 300;

/// How long a confirmed down may stay unannounced - every channel failed,
/// ran into its deadline, or had its queue full - before it is sent again.
/// Long next to any delivery, so a down still waiting its turn on a slow
/// channel is not doubled.
pub const REANNOUNCE_SECS: i64 = 600;

impl AlertState {
    /// The state of a monitor found mid-outage at startup (an incident is
    /// still open): its down was already announced by the previous run, so a
    /// still-down monitor must not alert again, and its recovery must be.
    fn resumed_down(threshold: u32) -> Self {
        Self {
            level: AlertLevel::Down,
            consecutive_down: threshold,
            ..Self::default()
        }
    }

    /// Count a down tick. `true` when this tick confirms the outage: the
    /// threshold is reached and the down has not been announced yet.
    pub(crate) fn observe_down(&mut self, threshold: u32) -> bool {
        self.consecutive_down = self.consecutive_down.saturating_add(1);
        self.consecutive_degraded = 0;
        let confirmed =
            self.consecutive_down >= threshold && (self.level != AlertLevel::Down || self.rearmed);
        if confirmed {
            self.rearmed = false;
            // The recovery of the outage before is old news.
            self.ended = None;
            self.recovery = None;
        }
        confirmed
    }

    /// An up tick ended the outage's incident, whatever the alert transitions
    /// below do with it (they are skipped while muted). The failure streak is
    /// over, and a down still standing as announced is re-armed: the next
    /// confirmed down opens a new incident and alerts. The recovery itself
    /// stays owed on `incident`, through [`Self::observe_up`].
    fn outage_ended(&mut self, incident: Option<i64>) {
        self.consecutive_down = 0;
        self.local_only_asked = None;
        self.announce_checked = None;
        self.reminded = None;
        self.rearmed = self.level == AlertLevel::Down;
        if self.rearmed {
            self.ended = incident;
        }
    }

    /// A tick under a silence or in a maintenance window: it counts for
    /// nothing, and breaks the streaks. Two failures before a deploy and one
    /// after it are not three in a row.
    fn muted(&mut self) {
        self.consecutive_down = 0;
        self.consecutive_degraded = 0;
    }

    /// Whether the outage is announced (or settled) and still going on.
    fn is_down(&self) -> bool {
        self.level == AlertLevel::Down && !self.rearmed
    }

    /// Count an up-but-slow tick (only when degraded alerts are on). `true`
    /// when this tick confirms the degradation, same threshold as down.
    fn observe_degraded(&mut self, threshold: u32) -> bool {
        self.consecutive_degraded = self.consecutive_degraded.saturating_add(1);
        self.consecutive_down = 0;
        self.consecutive_degraded >= threshold && self.level != AlertLevel::Degraded
    }

    /// Count a healthy tick. `true` when something was alerted before (the
    /// caller decides what a recovery from [`Self::level`] announces, then
    /// resets it to [`AlertLevel::Healthy`]).
    pub(crate) fn observe_up(&mut self) -> bool {
        self.consecutive_down = 0;
        self.consecutive_degraded = 0;
        self.local_only_asked = None;
        self.rearmed = false;
        self.announce_checked = None;
        self.reminded = None;
        self.degraded_checked = None;
        self.level != AlertLevel::Healthy
    }

    /// Whether a failed check, not counted yet, leaves the outage still to
    /// confirm: the threshold not reached with it, and nothing announced.
    fn confirming(&self, threshold: u32) -> bool {
        (self.level != AlertLevel::Down || self.rearmed)
            && self.consecutive_down.saturating_add(1) < threshold
    }

    /// Whether the confirmed outage is due a reminder, `every` seconds after
    /// it was last sent. A local-only down is not reminded of: the peers
    /// are asked again instead, and it becomes a real down if they agree.
    /// However long the reminder was held back (muted, a restart), one is
    /// due, never a burst.
    fn remind_due(&self, now: i64, every: u64) -> bool {
        self.level == AlertLevel::Down
            && self.local_only_asked.is_none()
            && self.reminded.is_some_and(|last| {
                now.saturating_sub(last) >= i64::try_from(every).unwrap_or(i64::MAX)
            })
    }

    /// Whether the down's delivery is due another look.
    fn reannounce_due(&self, now: i64, every: i64) -> bool {
        self.level == AlertLevel::Down
            && self
                .announce_checked
                .is_some_and(|checked| look_due(now, checked, every))
    }

    /// Whether a local-only down is due for another round of peer questions.
    fn reask_due(&self, now: i64) -> bool {
        self.level == AlertLevel::Down
            && self
                .local_only_asked
                .is_some_and(|asked| look_due(now, asked, LOCAL_ONLY_REASK_SECS))
    }
}

/// Whether something last looked at `at` is due another look at `now`. A
/// clock set back makes it due at once rather than hours from now: a look
/// too many changes nothing.
fn look_due(now: i64, at: i64, every: i64) -> bool {
    !(0..every).contains(&(now - at))
}

/// One monitor's (or peer's) alert state, owned by the supervisor and handed to
/// each task it spawns for that id. A task restarted by a config edit, or
/// after it stopped on its own, picks up where the previous one stopped: a
/// still-down monitor is not announced twice, and its recovery is not lost.
/// Empty until the first task seeds it (from the open incident).
///
/// It lives in memory, so it does not outlive the process: a panic in a
/// release build (`panic = "abort"`) ends the daemon, and the task spawned
/// after the restart seeds a new cell from the database - the open incident,
/// and its `notified` mark telling whether the down alert had gone out.
///
/// The task writes it back synchronously right after each transition's side
/// effect, so an abort (always at an `.await`) can at worst repeat an alert
/// whose delivery it interrupted, never lose one.
#[derive(Clone, Debug, Default)]
pub struct AlertCell(Arc<Mutex<Option<AlertState>>>);

impl AlertCell {
    pub(crate) fn get(&self) -> Option<AlertState> {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn set(&self, state: AlertState) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(state);
    }
}

/// Everything a monitor loop borrows from the application: storage, its HTTP
/// client, the coalescer inbox (every alert), the liveness beacon, and its
/// alert state.
pub struct MonitorDeps {
    pub store: Store,
    /// The shared MQTT connections, read by MQTT monitors.
    pub mqtt: Arc<crate::mqtt::MqttHub>,
    pub client: Client,
    /// The shared plain client for multi-vantage confirmation requests to the
    /// peers. Distinct from `client` on purpose: that one may be bound to the
    /// monitor's proxy, and a peer request must never ride a monitor's proxy.
    pub confirm_client: Client,
    pub alerts: mpsc::UnboundedSender<AlertMsg>,
    pub last_tick: Arc<AtomicU64>,
    /// Whether this host is the one that is offline.
    pub connectivity: Arc<Connectivity>,
    /// Survives this task: see [`AlertCell`].
    pub alert_state: AlertCell,
    /// How long a confirmed down may stay unannounced before it is sent
    /// again: [`REANNOUNCE_SECS`], a parameter so a test need not wait it.
    pub reannounce_secs: i64,
}

/// Spawn the probing loop for a single monitor. Aborting the returned handle
/// stops the loop (used by the supervisor when a monitor is removed or changed);
/// a shutdown signal lets it finish the current tick and exit cleanly.
#[must_use]
pub fn spawn_monitor(
    monitor: Monitor,
    config: watch::Receiver<Arc<Config>>,
    deps: MonitorDeps,
    shutdown: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(run(monitor, config, deps, shutdown))
}

/// How often a monitor's loop runs. A probe runs at its interval. A push
/// monitor's interval is something else - the longest silence it tolerates -
/// so short of healthy it is looked at at least every minute: ticking once
/// per interval let a nightly job's missed heartbeat go unnoticed for up to
/// a whole interval after its deadline, and then wait `fail_threshold` more
/// of them - days. A healthy one waits for its next heartbeat or its
/// deadline instead (see `push`).
fn evaluation_interval(monitor: &Monitor) -> std::time::Duration {
    match monitor.spec {
        MonitorKind::Push(_) => monitor.interval().min(PUSH_EVALUATION_MAX),
        _ => monitor.interval(),
    }
}

/// The database key holding when a monitor's current down was last sent.
fn reminded_key(monitor_id: &str) -> String {
    format!("{REMINDED_META_PREFIX}{monitor_id}")
}

/// `meta` key prefix of [`reminded_key`], swept with the monitor's rows.
pub(crate) const REMINDED_META_PREFIX: &str = "reminded:";

/// `meta` key prefix of when a monitor's last recovery was first sent, as
/// `<incident> <unix seconds>`, while some channel has not taken it. Swept with
/// the monitor's rows.
pub(crate) const RECOVERY_SENT_META_PREFIX: &str = "recovery_sent:";

/// `meta` key prefix of how long an MQTT monitor has been listening without a
/// message, as `<seconds> <topic>` (see [`crate::mqtt::Check::waited`]).
/// Swept with the monitor's rows.
pub(crate) const MQTT_WAITED_META_PREFIX: &str = "mqtt_waited:";

/// The longest a push monitor goes between two looks at its heartbeats.
const PUSH_EVALUATION_MAX: std::time::Duration = std::time::Duration::from_mins(1);

/// The phase shift for a monitor's first tick: a stable hash of its id spread
/// over the interval, capped at one minute. FNV-1a rather than std's
/// `DefaultHasher`, whose algorithm is unspecified and may change with the
/// toolchain: a monitor keeps its phase across restarts, reloads and upgrades.
fn stagger_offset(id: &str, interval: std::time::Duration) -> std::time::Duration {
    let span = interval.min(std::time::Duration::from_mins(1));
    span.mul_f64(f64::from(u32::try_from(fnv1a(id.as_bytes()) % 1000).unwrap_or(0)) / 1000.0)
}

/// When a probed monitor's checks run: every interval on its phase, or
/// `retry_interval_secs` after a failure that has not confirmed the outage
/// yet. Once the retries are over, the cadence goes back to the phase it
/// started on, as if they had never happened.
struct Cadence {
    ticker: tokio::time::Interval,
    start: tokio::time::Instant,
    every: std::time::Duration,
    retrying: bool,
}

impl Cadence {
    fn new(start: tokio::time::Instant, every: std::time::Duration) -> Self {
        let mut ticker = tokio::time::interval_at(start, every);
        // Back on the phase after a late tick: a host that was frozen wakes
        // up with every monitor due at once, and counting on from there kept
        // the whole fleet in lockstep.
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        Self {
            ticker,
            start,
            every,
            retrying: false,
        }
    }

    async fn tick(&mut self) {
        self.ticker.tick().await;
    }

    /// The next check `retry` from now, or - `None` - on the phase again.
    fn retry(&mut self, retry: Option<std::time::Duration>) {
        match retry {
            Some(retry) => {
                self.ticker.reset_after(retry);
                self.retrying = true;
            }
            None if self.retrying => {
                let now = tokio::time::Instant::now();
                let into = now.saturating_duration_since(self.start).as_nanos()
                    % self.every.as_nanos().max(1);
                let into = std::time::Duration::from_nanos(u64::try_from(into).unwrap_or(0));
                self.ticker.reset_at(now + self.every.saturating_sub(into));
                self.retrying = false;
            }
            None => {}
        }
    }
}

/// 64-bit FNV-1a: tiny, fixed forever, good enough to spread ids over phases.
fn fnv1a(bytes: &[u8]) -> u64 {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    bytes.iter().fold(OFFSET_BASIS, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(PRIME)
    })
}

/// Send an alert to the coalescer. It only fails once the coalescer is gone
/// (it returned, or shutdown is under way; a panic would have aborted a
/// release build before this), and then the alert is lost: say so
/// loudly rather than dropping it in silence.
fn send_alert(alerts: &mpsc::UnboundedSender<AlertMsg>, monitor_id: &str, message: AlertMsg) {
    if alerts.send(message).is_err() {
        error!(monitor = %monitor_id, "alert dropped: the alert coalescer is not running");
    }
}

#[allow(clippy::too_many_lines)]
async fn run(
    monitor: Monitor,
    config: watch::Receiver<Arc<Config>>,
    deps: MonitorDeps,
    mut shutdown: watch::Receiver<bool>,
) {
    let MonitorDeps {
        store,
        mqtt,
        client,
        confirm_client,
        alerts,
        last_tick,
        connectivity,
        alert_state,
        reannounce_secs,
    } = deps;
    // Fixed cadence: the tick interval does not drift by the probe duration.
    // The first tick is phase-shifted per monitor so a fleet sharing the same
    // interval doesn't probe - and insert - in lockstep at boot and then on
    // every aligned tick forever. The offset is a stable hash of the id (same
    // phase across restarts), capped so a long-interval monitor still gets its
    // first check within a minute of starting.
    let every = evaluation_interval(&monitor);
    let offset = stagger_offset(&monitor.id, every);
    let mut cadence = Cadence::new(tokio::time::Instant::now() + offset, every);
    // The exec directory comes from the environment (immutable for the process
    // lifetime), so one read outlives every config reload.
    let exec_dir = config.borrow().exec_dir.clone();
    // Re-attach to an incident left open by a previous run (restart mid-outage,
    // monitor edited live): it gets closed on the first healthy tick instead of
    // staying open forever, and a still-down monitor keeps its original start.
    let mut open_incident: Option<i64> = db::find_open_incident(&store, &monitor.id)
        .await
        .unwrap_or_else(|err| {
            // Carrying on as if there were none: said out loud, because a
            // down confirmed now opens a second incident beside it (both
            // are closed together on recovery).
            error!(monitor = %monitor.id, "cannot read the open incident: {err:#}");
            None
        });
    // The alert state of the previous task for this id, if the supervisor
    // restarted it; otherwise (daemon start) what the database says of it.
    let mut state = match alert_state.get() {
        Some(state) => state,
        None => resume(&store, &alerts, &config, &monitor, open_incident).await,
    };
    alert_state.set(state);
    // Push monitors are judged from stored heartbeats against their cadence,
    // counted from the first heartbeat expected (persisted, so a monitor that
    // never pinged still alerts across restarts): when one comes, when it is
    // late, or every `every` while it is not healthy.
    let mut heartbeat = match &monitor.spec {
        MonitorKind::Push(push) => {
            let already_down = open_incident.is_some() || state.is_down();
            Some(push::PushDriver::new(&store, &monitor, push, every, offset, already_down).await)
        }
        _ => None,
    };
    // An MQTT monitor reads its broker's cache through one evaluator for the
    // task's lifetime, which remembers the verdict on an unchanged payload.
    let mut mqtt_check = match &monitor.spec {
        MonitorKind::Mqtt(spec) => Some(
            mqtt.check(spec)
                .with_grace(crate::mqtt::grace(monitor.interval_secs, spec))
                .with_waited(load_mqtt_waited(&store, &monitor.id, &spec.topic).await),
        ),
        _ => None,
    };
    let mut waited_saved = mqtt_check
        .as_ref()
        .map_or_default(crate::mqtt::Check::waited);

    loop {
        if let Some(push) = heartbeat.as_mut() {
            tokio::select! {
                () = push.wait(&last_tick) => {}
                _ = shutdown.changed() => break,
            }
        } else {
            tokio::select! {
                () = cadence.tick() => {}
                _ = shutdown.changed() => break,
            }
        }
        // Liveness beacon: record that this scheduler loop iterated, independent of
        // the probe outcome (a hung probe never reaches here, so the timestamp goes
        // stale - exactly what the dead-man heartbeat and /healthz want to detect).
        // `fetch_max` across all monitors tracks the most recent tick of any of them.
        last_tick.fetch_max(
            u64::try_from(jiff::Timestamp::now().as_second()).unwrap_or(0),
            Ordering::Relaxed,
        );

        // No outcome means a push monitor still inside its first expected
        // window (or a read error), or an MQTT monitor whose connection is
        // still settling: status stays unknown, nothing to react to.
        let outcome = tick_outcome(
            &client,
            &store,
            &monitor,
            exec_dir.as_deref(),
            heartbeat.as_mut(),
            mqtt_check.as_mut(),
            &connectivity,
        )
        .await;
        if let Some(check) = &mqtt_check
            && worth_saving(waited_saved, check.waited())
        {
            waited_saved = check.waited();
            save_mqtt_waited(&store, &monitor.id, check.topic(), waited_saved).await;
        }
        let Some(outcome) = outcome else {
            continue;
        };

        // Every failure that survived its retries is worth a log line (the
        // page only shows "degraded" until the threshold confirms, so this is
        // where a blip's reason is visible). Quiet once the outage is
        // confirmed - "confirmed down" already said it.
        if !outcome.is_up() && state.level != AlertLevel::Down {
            warn!(
                monitor = %monitor.id,
                error = outcome.error.as_deref().unwrap_or("unknown"),
                "check failed"
            );
        }

        let (threshold, alert_on_degraded) = alert_settings(&config, &monitor.id);
        let reminded = state.reminded;
        let recovery = state.recovery.map(OwedRecovery::first_sent);
        let remind_every = monitor.repeat_alert_secs(&config.borrow().alerts);
        // A maintenance window (the config's, one planned through the API,
        // one a peer announced) or an ad-hoc silence (`hora silence`, POST
        // /api/silence): both read fresh each tick, so they apply at once and
        // stop muting the moment they end.
        let muted = muted(&store, &config, &monitor.id).await;
        // A failed check short of confirming the outage is run again sooner
        // (`retry_interval_secs`), unless muted: nothing would be confirmed.
        // A push monitor has no check to repeat.
        if heartbeat.is_none() {
            cadence.retry(
                monitor
                    .retry_interval_secs
                    .filter(|_| !muted && !outcome.is_up() && state.confirming(threshold))
                    .map(std::time::Duration::from_secs),
            );
        }
        // A heartbeat that did not come is confirmed as it is: its interval
        // (or its schedule's grace) was the tolerance. The anti-flap
        // threshold is for checks that ran and failed, and still applies to
        // a job that pushes `status=down`.
        let threshold = if outcome
            .reason
            .is_some_and(probe::FailureKind::is_missed_heartbeat)
        {
            1
        } else {
            threshold
        };
        // An incident is bound to confirmed-down alerts; any up tick (healthy
        // or merely degraded) ends it, whatever the alert state machine does -
        // including an incident inherited from a previous run, and even during
        // maintenance (the record should reflect the real outage span).
        if outcome.is_up() {
            if open_incident.is_some() || state.is_down() {
                state.outage_ended(open_incident);
                alert_state.set(state);
                // Muted or only degraded, no recovery is announced yet; the
                // coalescer still has to know what no longer explains, or
                // needs, an alert.
                send_alert(
                    &alerts,
                    &monitor.id,
                    AlertMsg::Ended {
                        id: monitor.id.clone(),
                    },
                );
            }
            close_open_incident(&store, &monitor.id, &mut open_incident).await;
        }

        if muted {
            state.muted();
            alert_state.set(state);
            if let Some(push) = heartbeat.as_mut() {
                push.plan(&outcome, state == AlertState::default());
            }
            // Checks are still recorded above; only alert transitions are skipped.
            if state.reminded != reminded {
                save_reminded(&store, &monitor.id, state.reminded).await;
            }
            continue;
        }

        // Burn-rate alerting is orthogonal to the up/down state machine: a
        // monitor flapping every few minutes never confirms down, yet burns
        // its budget - exactly what this catches. Healthy, armed monitors
        // cost nothing; once tripped, evaluation continues on up ticks so the
        // alert can re-arm when the windows cool.
        if let Some(slo_bp) = monitor.slo_uptime
            && (!outcome.is_up() || state.burn.any())
        {
            evaluate_burn(
                &store,
                &alerts,
                &monitor,
                slo_bp,
                &mut state.burn,
                reannounce_secs,
            )
            .await;
            alert_state.set(state);
        }

        if !outcome.is_up() {
            // Down resets degraded tracking; alert once `threshold` consecutive
            // failures confirm it (escalating from healthy or degraded).
            if state.observe_down(threshold) {
                error!(monitor = %monitor.id, failures = state.consecutive_down, "confirmed down");
                let snapshot = config.borrow().clone();
                let local_only = confirm_down(
                    &snapshot,
                    &store,
                    &confirm_client,
                    &alerts,
                    &monitor,
                    &outcome,
                    &mut open_incident,
                    false,
                )
                .await;
                state.level = AlertLevel::Down;
                let now = jiff::Timestamp::now().as_second();
                state.local_only_asked = local_only.then_some(now);
                state.announce_checked = Some(now);
                state.reminded = Some(now);
            } else if let Some(incident) = open_incident
                && let now = jiff::Timestamp::now().as_second()
                && state.reannounce_due(now, reannounce_secs)
                && {
                    // Part of the condition: a down that was delivered leaves
                    // the tick to the two branches below. At an interval as
                    // long as `reannounce_secs`, this look is due every time.
                    state.announce_checked = Some(now);
                    unannounced(&store, &monitor.id, incident).await
                }
            {
                // Not delivered: every channel failed, or dropped it - said
                // again, on the same incident, for as long as the outage
                // lasts.
                warn!(monitor = %monitor.id, "down still unannounced: sending it again");
                let snapshot = config.borrow().clone();
                let local_only = confirm_down(
                    &snapshot,
                    &store,
                    &confirm_client,
                    &alerts,
                    &monitor,
                    &outcome,
                    &mut open_incident,
                    true,
                )
                .await;
                let now = jiff::Timestamp::now().as_second();
                state.local_only_asked = local_only.then_some(now);
                state.announce_checked = Some(now);
                state.reminded = Some(now);
            } else if state.reask_due(jiff::Timestamp::now().as_second()) {
                let snapshot = config.borrow().clone();
                let still_local = reconfirm_local_down(
                    &snapshot,
                    &store,
                    &confirm_client,
                    &alerts,
                    &monitor,
                    &outcome,
                    open_incident,
                )
                .await;
                let now = jiff::Timestamp::now().as_second();
                state.local_only_asked = still_local.then_some(now);
                if !still_local {
                    // The usual down just went out: reminders count from it,
                    // and it is sent again if no channel takes it.
                    state.reminded = Some(now);
                    state.announce_checked = Some(now);
                }
            } else if let Some(every) = remind_every
                && state.remind_due(jiff::Timestamp::now().as_second(), every)
            {
                let snapshot = config.borrow().clone();
                remind_down(
                    &snapshot,
                    &store,
                    &alerts,
                    &monitor,
                    &outcome,
                    open_incident,
                )
                .await;
                state.reminded = Some(jiff::Timestamp::now().as_second());
            }
        } else if outcome.is_degraded() && alert_on_degraded {
            // Up but slow: same anti-flap threshold as down, separate state.
            let now = jiff::Timestamp::now().as_second();
            let confirmed = state.observe_degraded(threshold);
            let unsent = !confirmed
                && state
                    .degraded_checked
                    .is_some_and(|checked| look_due(now, checked, reannounce_secs))
                && {
                    state.degraded_checked = Some(now);
                    let warning = alert_once::STAGE_WARNING;
                    alert_once::should_alert(&store, Watch::Degraded, &monitor.id, warning).await
                };
            if confirmed || unsent {
                alert_degraded(&alerts, &monitor, &outcome);
                state.level = AlertLevel::Degraded;
                state.degraded_said = true;
                state.degraded_checked = Some(now);
            }
        } else if state.observe_up() {
            // Fully healthy (or degraded with the option off, treated as up)
            // after an alert.
            info!(monitor = %monitor.id, "recovered");
            // Through the coalescer too: the recovery of a folded down
            // alert stays silent (nothing was announced going down).
            let incident = state.ended.take();
            let degraded = std::mem::take(&mut state.degraded_said);
            let now = jiff::Timestamp::now().as_second();
            // Sent before a restart already: it is given up a day after that.
            let since = match incident {
                Some(incident) => recovery_sent(&store, &monitor.id, incident).await,
                None => None,
            };
            send_recovery(&alerts, &monitor, incident, degraded);
            state.recovery = incident.map(|incident| OwedRecovery {
                incident,
                since: since.unwrap_or(now),
                checked: now,
            });
            state.level = AlertLevel::Healthy;
        } else if let Some(owed) = &mut state.recovery
            && let now = jiff::Timestamp::now().as_second()
            && look_due(now, owed.checked, reannounce_secs)
        {
            owed.checked = now;
            let incident = owed.incident;
            match db::recovery_owed(&store, incident).await {
                Ok(Some(channels)) if !channels.is_empty() => {
                    let loaded = config
                        .borrow()
                        .channels
                        .iter()
                        .any(|channel| channels.iter().any(|owed| owed == channel.name()));
                    if now - owed.since < RECOVERY_RETRY_SECS {
                        // Removed, renamed or faulty: nothing to send to for
                        // now, and it may be back within the day.
                        if loaded {
                            warn!(monitor = %monitor.id, "recovery not taken by {}: sending it again", channels.join(", "));
                            send_recovery(&alerts, &monitor, Some(incident), false);
                        }
                    } else {
                        // Written down: a restart must not announce it weeks
                        // later to a channel that works again.
                        state.recovery = None;
                        if let Err(err) = db::forget_recovery(&store, incident).await {
                            warn!(monitor = %monitor.id, "cannot record that the recovery is given up: {err:#}");
                        }
                    }
                }
                Ok(_) => state.recovery = None,
                // Looked up again next time.
                Err(err) => {
                    warn!(monitor = %monitor.id, "cannot tell whether the recovery was sent: {err:#}");
                }
            }
        }
        // Written back right after the side effect, with no `.await` in
        // between: see [`AlertCell`].
        alert_state.set(state);
        if state.reminded != reminded {
            save_reminded(&store, &monitor.id, state.reminded).await;
        }
        let owed = state.recovery.map(OwedRecovery::first_sent);
        if owed != recovery {
            save_recovery_sent(&store, &monitor.id, owed).await;
        }
        if let Some(push) = heartbeat.as_mut() {
            push.plan(&outcome, state == AlertState::default());
        }
    }
}

/// Announce that the monitor is healthy again, to whoever was told it was not.
fn send_recovery(
    alerts: &mpsc::UnboundedSender<AlertMsg>,
    monitor: &Monitor,
    incident: Option<i64>,
    degraded: bool,
) {
    send_alert(
        alerts,
        &monitor.id,
        AlertMsg::Recovered(RecoveredAlert {
            id: monitor.id.clone(),
            name: monitor.name.clone(),
            notify: monitor.notify.clone(),
            incident,
            degraded,
        }),
    );
}

/// The alert state of a monitor at a daemon start, from the database:
///
/// - an open incident was already announced (or folded, which the coalescer
///   is told): a down still standing is not announced twice - unless its
///   record says it never was, the daemon having stopped between recording
///   the incident and delivering the alert. That down is confirmed again from
///   scratch and announced on the same incident;
/// - a closed one whose recovery some channel is still owed (it was muted, or
///   failed) is announced by the first healthy tick that is not muted;
/// - the degraded and burn-rate alerts that stand are not sent again.
async fn resume(
    store: &Store,
    alerts: &mpsc::UnboundedSender<AlertMsg>,
    config: &watch::Receiver<Arc<Config>>,
    monitor: &Monitor,
    open_incident: Option<i64>,
) -> AlertState {
    let id = &monitor.id;
    let now = jiff::Timestamp::now().as_second();
    let threshold = alert_settings(config, id).0;
    let mut state = AlertState::default();
    if let Some(incident) = open_incident {
        if unannounced(store, id, incident).await {
            warn!(monitor = %id, "open incident was never announced: confirming it again");
            // But a local-only down that went out before the peers confirmed
            // it was: whoever got that one is owed a recovery.
            let owed = db::recovery_owed(store, incident).await.ok().flatten();
            if owed.is_some_and(|channels| !channels.is_empty()) {
                state.level = AlertLevel::Down;
                state.rearmed = true;
            }
        } else {
            state = AlertState::resumed_down(threshold);
            resume_down(store, alerts, config, monitor, incident, &mut state).await;
            state.announce_checked = Some(now);
            // Its reminders go on from the last one sent; one unknown (none
            // recorded, a read error) counts from now.
            state.reminded = Some(
                db::meta_get(store, &reminded_key(id))
                    .await
                    .ok()
                    .flatten()
                    .and_then(|at| at.parse().ok())
                    .unwrap_or(now),
            );
        }
    } else {
        match db::incident_owing_recovery(store, id).await {
            Ok(Some(incident)) => {
                let sent = recovery_sent(store, id, incident).await;
                if sent.is_some_and(|sent| now - sent >= RECOVERY_RETRY_SECS) {
                    // Tried for a day, or stopped for weeks since: no news.
                    if let Err(err) = db::forget_recovery(store, incident).await {
                        warn!(monitor = %id, "cannot record that the recovery is given up: {err:#}");
                    }
                } else {
                    state = AlertState::resumed_down(threshold);
                    state.outage_ended(Some(incident));
                }
            }
            Ok(None) => {}
            Err(err) => error!(monitor = %id, "cannot tell whether a recovery is owed: {err:#}"),
        }
    }
    if alert_once::stands(store, Watch::Degraded, id).await {
        state.degraded_said = true;
        if open_incident.is_none() {
            state.level = AlertLevel::Degraded;
            state.degraded_checked = Some(now);
        }
    }
    if monitor.slo_uptime.is_some() {
        state.burn.fast = alert_once::stands(store, Watch::BurnFast, id).await;
        // A fast alert covers the slow one.
        state.burn.slow = state.burn.fast || alert_once::stands(store, Watch::BurnSlow, id).await;
        state.burn.checked = state.burn.any().then_some(now);
    }
    state
}

/// Keep when the current down was last sent (or forget it once the outage
/// is over), for a restart to go on from. A write error costs at most one
/// reminder early or late: logged, never fatal.
async fn save_reminded(store: &Store, monitor_id: &str, reminded: Option<i64>) {
    let key = reminded_key(monitor_id);
    let saved = match reminded {
        Some(at) => db::meta_set(store, &key, &at.to_string()).await,
        None => db::meta_delete(store, &key).await,
    };
    if let Err(err) = saved {
        warn!(monitor = %monitor_id, "cannot keep the reminder time: {err:#}");
    }
}

/// When the recovery of `incident` was first sent, if it was.
async fn recovery_sent(store: &Store, monitor_id: &str, incident: i64) -> Option<i64> {
    let key = format!("{RECOVERY_SENT_META_PREFIX}{monitor_id}");
    let recorded = db::meta_get(store, &key).await.ok().flatten()?;
    let (of, at) = recorded.split_once(' ')?;
    (of.parse() == Ok(incident)).then(|| at.parse().ok())?
}

/// Keep (or forget) what [`recovery_sent`] reads. A write error costs at most
/// a recovery tried for longer.
async fn save_recovery_sent(store: &Store, monitor_id: &str, sent: Option<(i64, i64)>) {
    let key = format!("{RECOVERY_SENT_META_PREFIX}{monitor_id}");
    let saved = match sent {
        Some((incident, at)) => db::meta_set(store, &key, &format!("{incident} {at}")).await,
        None => db::meta_delete(store, &key).await,
    };
    if let Err(err) = saved {
        warn!(monitor = %monitor_id, "cannot keep when the recovery was sent: {err:#}");
    }
}

/// How long the topic had been listened to in vain when Hora stopped. Another
/// topic's wait says nothing of this one.
async fn load_mqtt_waited(store: &Store, monitor_id: &str, topic: &str) -> std::time::Duration {
    let key = format!("{MQTT_WAITED_META_PREFIX}{monitor_id}");
    db::meta_get(store, &key)
        .await
        .ok()
        .flatten()
        .and_then(|recorded| {
            let (secs, of) = recorded.split_once(' ')?;
            (of == topic).then(|| secs.parse().ok())?
        })
        .map_or_default(std::time::Duration::from_secs)
}

/// Whether the wait moved enough to be written down: by a minute, or back to
/// nothing.
fn worth_saving(saved: std::time::Duration, waited: std::time::Duration) -> bool {
    saved != waited
        && (waited.is_zero() || saved.abs_diff(waited) >= std::time::Duration::from_mins(1))
}

async fn save_mqtt_waited(
    store: &Store,
    monitor_id: &str,
    topic: &str,
    waited: std::time::Duration,
) {
    let key = format!("{MQTT_WAITED_META_PREFIX}{monitor_id}");
    let saved = if waited.is_zero() {
        db::meta_delete(store, &key).await
    } else {
        db::meta_set(store, &key, &format!("{} {topic}", waited.as_secs())).await
    };
    if let Err(err) = saved {
        warn!(monitor = %monitor_id, "cannot keep how long the topic was waited for: {err:#}");
    }
}

/// Remind of a confirmed outage: the down alert again, "still down" and for
/// how long (from its incident), with its topology context read afresh,
/// through the coalescer - which sends it only where the down itself went.
///
/// Not for a monitor whose cause is down: the cause's reminder names it
/// among what it takes with it, and a dozen dependents saying so again each
/// on their own is the noise their folded downs were spared. Read from the
/// checks and not from what the coalescer folded, which it only remembers
/// until a restart.
async fn remind_down(
    config: &Config,
    store: &Store,
    alerts: &mpsc::UnboundedSender<AlertMsg>,
    monitor: &Monitor,
    outcome: &Outcome,
    open_incident: Option<i64>,
) {
    let (cause, impacted) = down_context(config, store, monitor).await;
    if let Some((cause, _)) = cause {
        info!(monitor = %monitor.id, %cause, "still down, as its cause is: no reminder of its own");
        return;
    }
    info!(monitor = %monitor.id, "still down: reminding");
    let started = match open_incident {
        Some(id) => db::incident_by_id(store, id)
            .await
            .unwrap_or_else(|err| {
                warn!(monitor = %monitor.id, "cannot read when the outage started: {err:#}");
                None
            })
            .map(|incident| incident.started_at),
        None => None,
    };
    let down_for_secs = started.map_or(0, |started| {
        u64::try_from(jiff::Timestamp::now().as_second().saturating_sub(started)).unwrap_or(0)
    });
    send_alert(
        alerts,
        &monitor.id,
        AlertMsg::Reminder(DownAlert {
            impacted,
            // One a channel takes counts as told, even if it missed the down.
            incident: open_incident,
            down_for_secs: Some(down_for_secs),
            ..down_alert(config, monitor, outcome.error.clone())
        }),
    );
}

/// A down alert for `monitor` with nothing but its place in the topology and
/// the error filled in.
fn down_alert(config: &Config, monitor: &Monitor, error: Option<String>) -> DownAlert {
    let recheck_secs = match monitor.spec {
        // Its interval is a tolerance, for one night's backup a day long.
        MonitorKind::Push(_) => monitor.interval_secs.min(heartbeat::GRACE_MAX_SECS),
        _ => monitor
            .interval_secs
            .saturating_add(self_check::longest_check_secs(monitor)),
    };
    DownAlert {
        id: monitor.id.clone(),
        name: monitor.name.clone(),
        error,
        upstreams: topology::transitive_upstreams(&config.monitors, &monitor.id)
            .into_iter()
            .map(str::to_owned)
            .collect(),
        cause_name: None,
        impacted: Vec::new(),
        notify: monitor.notify.clone(),
        vantage: None,
        event: None,
        local_only: false,
        incident: None,
        down_for_secs: None,
        again: false,
        recheck_secs,
    }
}

/// A monitor just confirmed down: resolve the topology context, open (or
/// resume) the incident record, ask the peers for a multi-vantage verdict,
/// and hand the alert to the coalescer, which may fold it into its root
/// cause's single notification. Returns whether the down is local-only (the
/// peers that answered all see the target up): the coalescer then sends it
/// to the quiet channels only, and the caller asks the peers again later.
/// `again`: no channel had taken it yet.
#[expect(
    clippy::too_many_arguments,
    reason = "the monitor loop's own context, passed on"
)]
async fn confirm_down(
    config: &Config,
    store: &Store,
    confirm_client: &Client,
    alerts: &mpsc::UnboundedSender<AlertMsg>,
    monitor: &Monitor,
    outcome: &Outcome,
    open_incident: &mut Option<i64>,
    again: bool,
) -> bool {
    let (cause, impacted_names) = down_context(config, store, monitor).await;

    // "What changed?": the most recent event marker (`hora event`) within the
    // lookback, phrased relative to now ("deploy api v2.3, 3 min before"). Read
    // errors just drop the annotation - it must never delay the alert.
    let event = correlated_event(store, jiff::Timestamp::now().as_second()).await;

    // Unless one is already open (resumed from a previous run mid-outage).
    // Recorded *before* the peers are consulted, so the incident history
    // never waits on the network.
    if open_incident.is_none() {
        *open_incident = open_incident_record(
            store,
            monitor,
            outcome,
            cause.as_ref().map(|(_, name)| name.as_str()),
            &impacted_names,
            event.as_deref(),
        )
        .await;
    }

    // Multi-vantage confirmation: bounded (one concurrent round, hard
    // deadline) and strictly fail-open - `None` means the alert reads exactly
    // as it would without the feature.
    let verdict = ask_peers(store, confirm_client, config, monitor, *open_incident).await;
    let local_only = verdict.as_ref().is_some_and(|verdict| verdict.local_only);
    // Written too when an earlier try on this incident was local-only and this
    // one is not: a restart would take it for local-only still, ask the peers
    // again and send a second down.
    if local_only || recorded_local_only(store, *open_incident).await {
        record_routing(store, monitor, *open_incident, local_only).await;
    }

    // The coalescer groups on the *configured* upstreams: in a cascade this
    // monitor often confirms a tick before its upstream is derivably down,
    // so the derived cause alone would lose the race.
    send_alert(
        alerts,
        &monitor.id,
        AlertMsg::Down(DownAlert {
            cause_name: cause.map(|(_, name)| name),
            impacted: impacted_names,
            vantage: verdict.map(|verdict| verdict.text),
            event,
            local_only,
            incident: *open_incident,
            again,
            ..down_alert(config, monitor, outcome.error.clone())
        }),
    );
    local_only
}

/// Whether an open incident's down alert is still to be announced. A read
/// error says no: alerting twice on a database hiccup is the lesser promise
/// to break only when we know, and the question is asked again later.
async fn unannounced(store: &Store, monitor_id: &str, incident_id: i64) -> bool {
    match db::incident_notified(store, incident_id).await {
        Ok(notified) => !notified,
        Err(err) => {
            warn!(monitor = %monitor_id, "cannot tell whether the open incident was announced: {err:#}");
            false
        }
    }
}

/// A daemon start that finds an outage already announced or folded: tell the
/// coalescer, whose memory the restart wiped. It covers its dependents again;
/// folded, it is announced if its cause is back and it is not; local-only
/// (recorded in its `local_only` column), its recovery goes only to whoever
/// received the down, and while the peers have not confirmed it they keep
/// being asked.
async fn resume_down(
    store: &Store,
    alerts: &mpsc::UnboundedSender<AlertMsg>,
    config: &watch::Receiver<Arc<Config>>,
    monitor: &Monitor,
    incident_id: i64,
    state: &mut AlertState,
) {
    let unread = |err: &db::Error| {
        error!(monitor = %monitor.id, "failed to read how the incident was announced: {err:#}");
    };
    let local_only = db::incident_local_only(store, incident_id)
        .await
        .inspect_err(unread)
        .unwrap_or_default();
    let folded = db::incident_folded(store, incident_id)
        .await
        .inspect_err(unread)
        .unwrap_or_default();
    let recorded = db::incident_by_id(store, incident_id)
        .await
        .inspect_err(unread)
        .unwrap_or_default();
    let (error, vantage, event) =
        recorded.map_or_default(|incident| (incident.error, incident.vantage, incident.event));
    let snapshot = config.borrow().clone();
    send_alert(
        alerts,
        &monitor.id,
        AlertMsg::Resumed(ResumedDown {
            alert: DownAlert {
                vantage,
                event,
                incident: Some(incident_id),
                ..down_alert(&snapshot, monitor, error)
            },
            folded,
            local_only,
        }),
    );
    if local_only == Some(true) {
        state.local_only_asked = Some(jiff::Timestamp::now().as_second());
    }
}

/// Multi-vantage confirmation: bounded (one concurrent round, hard deadline)
/// and strictly fail-open - `None` means the alert reads exactly as it would
/// without the feature. The verdict is recorded on the incident too (best
/// effort), so the post-mortem can replay what the mesh saw, not just what
/// this node saw.
async fn ask_peers(
    store: &Store,
    confirm_client: &Client,
    config: &Config,
    monitor: &Monitor,
    open_incident: Option<i64>,
) -> Option<crate::mesh::confirm::DownVerdict> {
    let verdict = crate::mesh::confirm::confirm_with_peers(confirm_client, config, monitor).await;
    if let Some(verdict) = &verdict {
        info!(monitor = %monitor.id, verdict = %verdict.text, "multi-vantage verdict");
        if let Some(incident_id) = open_incident
            && let Err(err) = db::update_incident_vantage(store, incident_id, &verdict.text).await
        {
            error!(monitor = %monitor.id, "failed to record vantage verdict: {err:#}");
        }
    }
    verdict
}

/// Whether the incident is on record as local-only. A read error says no.
async fn recorded_local_only(store: &Store, open_incident: Option<i64>) -> bool {
    match open_incident {
        Some(incident) => db::incident_local_only(store, incident)
            .await
            .is_ok_and(|recorded| recorded == Some(true)),
        None => false,
    }
}

/// Persist how the incident's down was routed (see
/// [`db::set_incident_local_only`]), so a restart routes its recovery the
/// same way. Best effort: a failed write only costs that after a restart.
async fn record_routing(
    store: &Store,
    monitor: &Monitor,
    open_incident: Option<i64>,
    local_only: bool,
) {
    if let Some(incident_id) = open_incident
        && let Err(err) = db::set_incident_local_only(store, incident_id, local_only).await
    {
        error!(monitor = %monitor.id, "failed to record the incident's routing: {err:#}");
    }
}

/// A local-only down that lasts: ask the peers again. Once they no longer
/// all see the target up - they see it down too, or can no longer answer,
/// which is no contradiction either - the down goes out to the usual
/// channels (once: the caller stops asking). Returns whether it is still
/// local-only.
async fn reconfirm_local_down(
    config: &Config,
    store: &Store,
    confirm_client: &Client,
    alerts: &mpsc::UnboundedSender<AlertMsg>,
    monitor: &Monitor,
    outcome: &Outcome,
    open_incident: Option<i64>,
) -> bool {
    let verdict = ask_peers(store, confirm_client, config, monitor, open_incident).await;
    if verdict.as_ref().is_some_and(|verdict| verdict.local_only) {
        return true;
    }
    warn!(monitor = %monitor.id, "local-only down now confirmed: alerting");
    record_routing(store, monitor, open_incident, false).await;
    // The local-only down marked the incident announced; the real one is not
    // yet, and has to be sent again if every channel fails.
    if let Some(incident_id) = open_incident
        && let Err(err) = db::mark_incident_unannounced(store, incident_id).await
    {
        error!(monitor = %monitor.id, "failed to record the down as unannounced: {err:#}");
    }
    let (cause, impacted_names) = down_context(config, store, monitor).await;
    send_alert(
        alerts,
        &monitor.id,
        AlertMsg::Down(DownAlert {
            cause_name: cause.map(|(_, name)| name),
            impacted: impacted_names,
            vantage: verdict.map(|verdict| verdict.text),
            event: correlated_event(store, jiff::Timestamp::now().as_second()).await,
            incident: open_incident,
            ..down_alert(config, monitor, outcome.error.clone())
        }),
    );
    false
}

/// How far back a recorded event still counts as "what changed" for a down
/// that confirms now. An hour: long enough for a slow rollout to bite, short
/// enough that yesterday's deploy is not blamed for today's outage.
const EVENT_LOOKBACK_SECS: i64 = 3600;

/// The correlated-event phrase for a down confirming at `now` ("deploy api
/// v2.3, 3 min before"), or `None` when no event was recorded within the
/// lookback. A read error drops the annotation (logged), never the alert.
async fn correlated_event(store: &Store, now: i64) -> Option<String> {
    match db::latest_event_before(store, now, EVENT_LOOKBACK_SECS).await {
        Ok(found) => found.map(|event| event_phrase(&event.title, now - event.created_at)),
        Err(err) => {
            error!("failed to read event markers: {err:#}");
            None
        }
    }
}

/// `"deploy api v2.3, 3 min 10 s before"` - the phrase stored on the incident and
/// appended to the alert (each channel prefixes its own "recent change:").
fn event_phrase(title: &str, age_secs: i64) -> String {
    format!("{title}, {} before", crate::fmt::duration(age_secs))
}

/// Live alert settings for this tick, read fresh so a reloaded threshold
/// applies immediately: (this monitor's fail threshold, degraded alerts
/// enabled).
fn alert_settings(config: &watch::Receiver<Arc<Config>>, monitor_id: &str) -> (u32, bool) {
    let snapshot = config.borrow();
    (
        snapshot.fail_threshold(monitor_id),
        snapshot.alerts.alert_on_degraded,
    )
}

/// Whether this id's alerts are muted right now: inside a maintenance window
/// (see [`crate::planned`]) or under an ad-hoc silence. The same question for
/// a monitor and for a watched peer (by its listen id).
pub(crate) async fn muted(store: &Store, config: &watch::Receiver<Arc<Config>>, id: &str) -> bool {
    let snapshot = config.borrow().clone();
    muted_under(store, &snapshot, id).await
}

/// [`muted`] against a config already in hand: the one answer every alert
/// asks for - a down, a certificate or a domain about to expire, a new
/// release - so that a silence mutes whatever a maintenance window does.
pub(crate) async fn muted_under(store: &Store, config: &Config, id: &str) -> bool {
    crate::planned::in_maintenance(store, config, id, jiff::Timestamp::now()).await
        || silenced(store, id).await
}

/// Announce a confirmed-degraded monitor (up, but over its latency budget).
fn alert_degraded(alerts: &mpsc::UnboundedSender<AlertMsg>, monitor: &Monitor, outcome: &Outcome) {
    let latency_ms = outcome.latency_ms;
    warn!(monitor = %monitor.id, ?latency_ms, "degraded");
    send_alert(
        alerts,
        &monitor.id,
        AlertMsg::Degraded(DegradedAlert {
            id: monitor.id.clone(),
            name: monitor.name.clone(),
            latency_ms,
            // Only a push carries one: the job's own `msg`.
            detail: outcome.error.clone(),
            notify: monitor.notify.clone(),
        }),
    );
}

/// Whether an ad-hoc silence covers this monitor right now. A read error fails
/// open (logged, not silenced): a database hiccup must never mute an alert.
pub(crate) async fn silenced(store: &Store, monitor_id: &str) -> bool {
    match db::is_silenced(store, monitor_id, jiff::Timestamp::now().as_second()).await {
        Ok(silenced) => silenced,
        Err(err) => {
            error!(monitor = %monitor_id, "failed to read silences: {err:#}");
            false
        }
    }
}

/// Close the open incident, if any. Failures are logged, never fatal.
async fn close_open_incident(store: &Store, monitor_id: &str, open_incident: &mut Option<i64>) {
    if open_incident.take().is_some()
        && let Err(err) = db::end_open_incidents(store, monitor_id).await
    {
        error!(monitor = %monitor_id, "failed to close incident: {err:#}");
    }
}

/// One tick's outcome: probe active monitors (recording the check), run exec
/// checks, read MQTT topics, evaluate stored heartbeats for push monitors.
/// `None` means nothing to react to yet.
async fn tick_outcome(
    client: &Client,
    store: &Store,
    monitor: &Monitor,
    exec_dir: Option<&std::path::Path>,
    heartbeat: Option<&mut push::PushDriver>,
    mqtt: Option<&mut crate::mqtt::Check<'_>>,
    connectivity: &Arc<Connectivity>,
) -> Option<Outcome> {
    let began = tokio::time::Instant::now();
    let outcome = match &monitor.spec {
        // Built with the task for every push monitor.
        MonitorKind::Push(_) => return heartbeat?.evaluate(store, monitor, connectivity).await,
        MonitorKind::Exec(spec) => match exec_dir {
            Some(dir) => crate::exec::run(dir, monitor, spec)
                .await
                .excusing_exhaustion(),
            // Config validation guarantees the directory; defensive only.
            None => crate::probe::Outcome::down(
                crate::probe::FailureKind::Plugin,
                "HORA_EXEC_DIR is not set".to_owned(),
            ),
        },
        // Built with the task for every MQTT monitor.
        MonitorKind::Mqtt(_) => mqtt?.verdict()?,
        MonitorKind::Http(spec) => probe::run(client, monitor, NetworkProbe::Http(spec)).await,
        MonitorKind::Tcp(spec) => probe::run(client, monitor, NetworkProbe::Tcp(spec)).await,
        MonitorKind::Icmp(spec) => probe::run(client, monitor, NetworkProbe::Icmp(spec)).await,
        MonitorKind::Dns(spec) => probe::run(client, monitor, NetworkProbe::Dns(spec)).await,
    };
    // A check this host could not run (out of descriptors, of memory) is no
    // verdict on the target: nothing recorded, nothing counted, and the node
    // reports itself degraded instead (see `probe::local`).
    if outcome.is_local_fault() {
        probe::local::note(
            &monitor.id,
            outcome.error.as_deref().unwrap_or("out of resources"),
            jiff::Timestamp::now().as_second(),
        );
        return None;
    }
    if outcome.is_up() {
        connectivity.reached(monitor, began).await;
    } else if connectivity.excuses(monitor, outcome.reason, began).await {
        // Same for one that found no network (see `connectivity`).
        info!(monitor = %monitor.id, "check skipped: this host is offline");
        return None;
    }
    if let Err(err) = db::insert_check(store, &monitor.id, &outcome).await {
        error!(monitor = %monitor.id, "failed to record check: {err:#}");
    }
    Some(outcome)
}

/// Open an incident record for a confirmed-down monitor; `None` (logged) when
/// the insert fails, so a database hiccup never blocks the alert itself.
async fn open_incident_record(
    store: &Store,
    monitor: &Monitor,
    outcome: &Outcome,
    cause: Option<&str>,
    impacted: &[String],
    event: Option<&str>,
) -> Option<i64> {
    match db::insert_incident_start(
        store,
        &monitor.id,
        outcome.error.as_deref(),
        outcome.reason,
        cause,
        impacted,
        outcome.snapshot.as_deref(),
        event,
    )
    .await
    {
        Ok(incident_id) => Some(incident_id),
        Err(err) => {
            error!(monitor = %monitor.id, "failed to record incident: {err:#}");
            None
        }
    }
}

/// Multi-window burn-rate evaluation (Google SRE): page when ~2% of the error
/// budget burns within an hour (confirmed by the last 5 minutes, so a stale
/// spike never pages), warn when ~5% burns within six hours (confirmed by 30
/// minutes). A fast alert subsumes the slow one for the same episode.
async fn evaluate_burn(
    store: &Store,
    alerts: &mpsc::UnboundedSender<AlertMsg>,
    monitor: &Monitor,
    slo_bp: u32,
    state: &mut BurnAlerts,
    reannounce_secs: i64,
) {
    let window_days = monitor.slo_window_days();
    let now = jiff::Timestamp::now().as_second();
    let before = *state;

    let burn_1h = burn_window(store, &monitor.id, now - 3600, slo_bp).await;
    let fast_threshold = slo::fast_burn_threshold_x10(window_days);
    let fast_now = burn_1h >= fast_threshold
        && burn_window(store, &monitor.id, now - 300, slo_bp).await >= fast_threshold;
    if fast_now {
        if !state.fast || burn_unsent(store, monitor, Watch::BurnFast, state, reannounce_secs).await
        {
            state.fast = true;
            state.slow = true;
            state.checked = Some(now);
            fire_burn_alert(store, alerts, monitor, slo_bp, burn_1h, "1h").await;
        }
        return;
    }
    if burn_1h < fast_threshold {
        state.fast = false;
    }

    let burn_6h = burn_window(store, &monitor.id, now - 6 * 3600, slo_bp).await;
    let slow_threshold = slo::slow_burn_threshold_x10(window_days);
    let slow_now = burn_6h >= slow_threshold
        && burn_window(store, &monitor.id, now - 1800, slo_bp).await >= slow_threshold;
    if slow_now && !state.slow {
        state.slow = true;
        state.checked = Some(now);
        fire_burn_alert(store, alerts, monitor, slo_bp, burn_6h, "6h").await;
    } else if burn_6h < slow_threshold {
        state.slow = false;
    } else if slow_now
        && !before.fast
        && burn_unsent(store, monitor, Watch::BurnSlow, state, reannounce_secs).await
    {
        fire_burn_alert(store, alerts, monitor, slo_bp, burn_6h, "6h").await;
    }
    // Cooled: the next one alerts again, after a restart too.
    if before.fast && !state.fast {
        let said = alert_once::stands(store, Watch::BurnFast, &monitor.id).await;
        alert_once::rearm(store, Watch::BurnFast, &monitor.id).await;
        if state.slow && said {
            // Subsumed by the fast alert that went out: said already.
            let warning = alert_once::STAGE_WARNING;
            alert_once::mark_delivered(store, Watch::BurnSlow, &monitor.id, warning).await;
        }
    }
    if before.slow && !state.slow {
        alert_once::rearm(store, Watch::BurnSlow, &monitor.id).await;
    }
    if !state.any() {
        state.checked = None;
    }
}

/// Whether the burn-rate alert sent a while ago reached no channel, and is
/// to be sent again.
async fn burn_unsent(
    store: &Store,
    monitor: &Monitor,
    watch: Watch,
    state: &mut BurnAlerts,
    every: i64,
) -> bool {
    let now = jiff::Timestamp::now().as_second();
    if state
        .checked
        .is_some_and(|checked| !look_due(now, checked, every))
    {
        return false;
    }
    state.checked = Some(now);
    alert_once::should_alert(store, watch, &monitor.id, alert_once::STAGE_WARNING).await
}

/// The burn rate over one lookback window, in tenths. A read error counts as
/// zero: never alert (or re-arm) off unreadable data.
async fn burn_window(store: &Store, id: &str, since: i64, slo_bp: u32) -> i64 {
    match db::availability(store, id, since).await {
        Ok((available, total)) => slo::burn_rate_x10(available, total, slo_bp),
        Err(err) => {
            error!(monitor = %id, "failed to read availability: {err:#}");
            0
        }
    }
}

/// Send a [`BurnAlert`], with the exhaustion estimate computed from the full
/// SLO window, on the daily counts the status page and the digest go by.
async fn fire_burn_alert(
    store: &Store,
    alerts: &mpsc::UnboundedSender<AlertMsg>,
    monitor: &Monitor,
    slo_bp: u32,
    burn_x10: i64,
    window: &'static str,
) {
    let window_days = monitor.slo_window_days();
    let now = jiff::Timestamp::now().as_second();
    // No estimate beats a wrong one: unreadable history drops the ETA only.
    let exhausted_in_secs =
        match db::daily_all(store, slo::window_start(window_days, now), now).await {
            Ok(daily) => {
                let days = daily.get(&monitor.id).map_or_default(Vec::as_slice);
                let remaining =
                    slo::remaining_from_days(days, window_days, slo_bp, monitor.interval_secs, now);
                slo::exhausted_in_secs(remaining, burn_x10, slo_bp)
            }
            Err(_) => None,
        };
    warn!(
        monitor = %monitor.id,
        burn_x10, window, "error budget burning"
    );
    send_alert(
        alerts,
        &monitor.id,
        AlertMsg::Burn(BurnAlert {
            id: monitor.id.clone(),
            name: monitor.name.clone(),
            burn_rate_x10: burn_x10,
            window,
            exhausted_in_secs,
            fast: window == "1h",
            notify: monitor.notify.clone(),
        }),
    );
}

/// Compute topology annotation for a down alert: the nearest down upstream
/// (`cause`, as config id + display name) if any, or the list of impacted
/// dependents (`impacted`) if this monitor is a root cause. Returns
/// `(None, vec![])` when the monitor has no topology configured.
///
/// An upstream is down by its *own* threshold, as its alert and its card on
/// the page have it: judged by this monitor's, a database confirmed on its
/// first failure would not yet be the cause of an API that waits for three,
/// and an upstream that waits for three would be blamed by a symptom that
/// confirms at one.
async fn down_context(
    config: &Config,
    store: &Store,
    monitor: &Monitor,
) -> (Option<(String, String)>, Vec<String>) {
    let upstreams = topology::transitive_upstreams(&config.monitors, &monitor.id);
    for up_id in &upstreams {
        let threshold_i64 = i64::from(config.fail_threshold(up_id));
        let Ok(recent) = db::recent_checks(store, up_id, threshold_i64).await else {
            continue;
        };
        // As the page has it: an open incident is a confirmed outage. Asked
        // only when the checks alone do not settle it.
        let mut state = db::derive_status(&recent, threshold_i64);
        if state == MonitorState::Degraded {
            let open = db::find_open_incident(store, up_id).await;
            let open = open.is_ok_and(|incident| incident.is_some());
            state = db::derive_confirmed_status(&recent, threshold_i64, open);
        }
        if state == MonitorState::Down
            && let Some(name) = topology::monitor_name(&config.monitors, up_id)
        {
            return (Some(((*up_id).to_owned(), name.to_owned())), Vec::new());
        }
    }

    let dependents = topology::transitive_dependents(&config.monitors, &monitor.id);
    let impacted: Vec<String> = dependents
        .iter()
        .filter_map(|dep_id| topology::monitor_name(&config.monitors, dep_id).map(String::from))
        .collect();

    (None, impacted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::status::CheckStatus;

    use std::time::Duration;

    /// A push monitor's interval is its tolerance, not how often it is
    /// looked at: a daily job is judged every minute, a probe at its pace.
    #[test]
    fn push_monitors_are_evaluated_at_least_every_minute() {
        let config = crate::config::parse(
            r#"
            [page]
            [server]
            [[monitors]]
            id = "nightly"
            name = "Nightly"
            kind = "push"
            interval_secs = 90000
            push_token = "0123456789abcdef"
            [[monitors]]
            id = "fast"
            name = "Fast"
            kind = "push"
            interval_secs = 20
            push_token = "0123456789abcdef"
            [[monitors]]
            id = "web"
            name = "Web"
            target = "https://example.com"
            interval_secs = 600
            "#,
        )
        .expect("config");
        let every =
            |id: &str| evaluation_interval(config.monitors.iter().find(|m| m.id == id).unwrap());
        assert_eq!(every("nightly"), std::time::Duration::from_mins(1));
        assert_eq!(every("fast"), std::time::Duration::from_secs(20));
        assert_eq!(every("web"), std::time::Duration::from_mins(10));
    }

    /// A reminder is due every period after the down was last sent, once
    /// however long it was held back, and never for a local-only down or
    /// once the outage is over.
    #[test]
    fn a_reminder_is_due_once_per_period_of_a_confirmed_outage() {
        let mut state = AlertState::resumed_down(2);
        assert!(!state.remind_due(1000, 60), "no send time, no reminder");
        state.reminded = Some(100);
        assert!(!state.remind_due(159, 60));
        assert!(state.remind_due(160, 60));
        assert!(state.remind_due(10_000, 60), "held back: one is due");
        state.reminded = Some(10_000);
        assert!(!state.remind_due(10_000, 60), "not a burst");
        state.local_only_asked = Some(10_000);
        assert!(!state.remind_due(20_000, 60));
        state.local_only_asked = None;
        state.observe_up();
        state.level = AlertLevel::Healthy;
        assert!(!state.remind_due(20_000, 60));
    }

    #[test]
    fn a_degradation_is_confirmed_at_the_threshold_and_said_once() {
        let mut state = AlertState::default();
        assert!(!state.observe_degraded(3));
        assert!(!state.observe_degraded(3));
        assert!(state.observe_degraded(3), "the third slow answer in a row");
        state.level = AlertLevel::Degraded;
        assert!(!state.observe_degraded(3), "already said");
        // A down in between starts the count again.
        let mut state = AlertState::default();
        assert!(!state.observe_degraded(2));
        assert!(!state.observe_down(5));
        assert!(!state.observe_degraded(2));
        assert!(state.observe_degraded(2));
    }

    #[test]
    fn a_resumed_outage_is_already_confirmed() {
        // One more down tick after a restart must not announce it again,
        // nor read as a first failure on the way to the threshold.
        let mut state = AlertState::resumed_down(3);
        assert_eq!(state.consecutive_down, 3);
        assert!(!state.observe_down(3));
        assert!(state.observe_up(), "its recovery is owed");
    }

    #[test]
    fn either_burn_alert_keeps_the_evaluation_going() {
        let alerts = |fast, slow| BurnAlerts {
            fast,
            slow,
            checked: None,
        };
        assert!(!alerts(false, false).any());
        assert!(alerts(true, false).any());
        assert!(alerts(false, true).any());
        assert!(alerts(true, true).any());
    }

    /// A monitor with a 99.9 % target, its channel a recording webhook, and
    /// a way to write its checks at chosen minutes before now.
    struct Burning {
        store: Store,
        alerts: mpsc::UnboundedSender<AlertMsg>,
        _config: watch::Sender<Arc<Config>>,
        _shutdown: watch::Sender<bool>,
        monitor: Monitor,
        posts: crate::testing::Posts,
        now: i64,
    }

    impl Burning {
        async fn new() -> Self {
            let (url, posts) = crate::testing::webhook_sink().await;
            let config = Arc::new(
                crate::config::parse(&format!(
                    r#"
                    [page]
                    [server]
                    [[channels]]
                    name = "hook"
                    type = "webhook"
                    url = "{url}"
                    [[monitors]]
                    id = "api"
                    name = "API"
                    target = "https://example.com"
                    interval_secs = 30
                    slo_uptime = 99.9
                    "#
                ))
                .expect("config"),
            );
            let client = crate::http::client(None).expect("client");
            let store = Store::in_memory().await;
            let (config_tx, config_rx) = watch::channel(Arc::clone(&config));
            let (alerts, inbox) = mpsc::unbounded_channel();
            let (shutdown_tx, shutdown_rx) = watch::channel(false);
            let notifier = crate::notifications::shared(&config, &client);
            crate::coalesce::spawn(config_rx, notifier, store.clone(), inbox, shutdown_rx);
            Self {
                store,
                alerts,
                _config: config_tx,
                _shutdown: shutdown_tx,
                monitor: config.monitors[0].clone(),
                posts,
                now: jiff::Timestamp::now().as_second(),
            }
        }

        /// One check every 30 s over the last `hours`, down at the given
        /// minutes before now, up otherwise.
        async fn history(&self, hours: i64, down_at_minutes: &[i64]) {
            sqlx::query("DELETE FROM checks")
                .execute(self.store.sqlx())
                .await
                .unwrap();
            for step in 1..=hours * 120 {
                let ago = step * 30;
                let down = down_at_minutes.contains(&(ago / 60)) && ago % 60 == 0;
                sqlx::query("INSERT INTO checks (monitor_id, time, status) VALUES ('api', ?, ?)")
                    .bind(self.now - ago)
                    .bind(i64::from(!down))
                    .execute(self.store.sqlx())
                    .await
                    .unwrap();
            }
        }

        async fn evaluate(&self, state: &mut BurnAlerts) {
            let every = REANNOUNCE_SECS;
            evaluate_burn(&self.store, &self.alerts, &self.monitor, 9990, state, every).await;
            // Through the coalescer's queues and to the webhook.
            tokio::time::sleep(Duration::from_millis(500)).await;
        }

        /// The `(event, window)` of every alert sent so far.
        fn sent(&self) -> Vec<(String, String)> {
            self.posts
                .lock()
                .unwrap()
                .iter()
                .map(|post| {
                    (
                        post["event"].as_str().unwrap_or_default().to_owned(),
                        post["burn_window"].as_str().unwrap_or_default().to_owned(),
                    )
                })
                .collect()
        }
    }

    /// The budget burning fast - an outage going on - pages once, on the
    /// hour's figure, and is not repeated while it lasts; a spike that is
    /// over (nothing down in the last five minutes) pages nobody.
    #[tokio::test]
    async fn a_fast_burn_pages_once_and_a_past_spike_does_not() {
        let burning = Burning::new().await;
        let fast = |alert: &str| (alert.to_owned(), "1h".to_owned());

        // Down for the last ten minutes: the hour and its last five agree.
        burning.history(6, &(1..=10).collect::<Vec<_>>()).await;
        let mut state = BurnAlerts::default();
        burning.evaluate(&mut state).await;
        assert!(state.fast && state.slow, "a fast alert covers the slow one");
        assert_eq!(burning.sent(), [fast("budget_burn")]);
        burning.evaluate(&mut state).await;
        assert_eq!(burning.sent().len(), 1, "said again while it lasts");

        // Over and cooled: armed again, both of them.
        burning.history(6, &[]).await;
        burning.evaluate(&mut state).await;
        assert_eq!(state, BurnAlerts::default());

        // The same ten minutes, forty minutes ago: the hour still burns, the
        // last five minutes and the last thirty do not.
        burning.history(6, &(40..=49).collect::<Vec<_>>()).await;
        let mut state = BurnAlerts::default();
        burning.evaluate(&mut state).await;
        assert_eq!(state, BurnAlerts::default());
        assert_eq!(burning.sent().len(), 1, "a spike that is over paged");
    }

    /// A slow leak - one failed check now and then - warns once on the six
    /// hours' figure, and re-arms when the windows have cooled.
    #[tokio::test]
    async fn a_slow_burn_warns_once_and_re_arms_when_it_cools() {
        let burning = Burning::new().await;
        // About 1 % of failures: ten times the budget, under the fast
        // threshold (14.4), over the slow one (6) - with one of them in the
        // last half hour and none in the last five minutes.
        let leak = [10, 100, 150, 200, 250, 300, 350];
        burning.history(6, &leak).await;
        let mut state = BurnAlerts::default();
        burning.evaluate(&mut state).await;
        assert!(state.slow && !state.fast);
        assert_eq!(
            burning.sent(),
            [("budget_burn".to_owned(), "6h".to_owned())]
        );
        burning.evaluate(&mut state).await;
        assert_eq!(burning.sent().len(), 1, "warned again while it lasts");

        // The leak without its recent failure: six hours still burn, the
        // last half hour does not. Nothing new, and the alert stays armed
        // as sent (it re-arms on the six hours, not on the half hour).
        burning.history(6, &leak[1..]).await;
        burning.evaluate(&mut state).await;
        assert!(state.slow);
        assert_eq!(burning.sent().len(), 1);

        // Cooled: nothing failed. Both are armed again, and the next leak
        // warns anew.
        burning.history(6, &[]).await;
        burning.evaluate(&mut state).await;
        assert_eq!(state, BurnAlerts::default());
        burning.history(6, &leak).await;
        burning.evaluate(&mut state).await;
        assert_eq!(burning.sent().len(), 2);
    }

    #[tokio::test]
    async fn a_recent_event_is_named_with_its_age() {
        let store = Store::in_memory().await;
        assert_eq!(correlated_event(&store, 10_000).await, None);
        let now = jiff::Timestamp::now().as_second();
        db::insert_event(&store, "deploy api v2.3").await.unwrap();
        // Three minutes later: named, with how long before.
        let phrase = correlated_event(&store, now + 180).await.expect("an event");
        assert!(phrase.starts_with("deploy api v2.3, 3 min"), "{phrase}");
        // Past the lookback it is yesterday's news.
        assert_eq!(
            correlated_event(&store, now + EVENT_LOOKBACK_SECS + 60).await,
            None
        );
    }

    #[test]
    fn an_unannounced_down_is_looked_at_again_until_the_outage_ends() {
        let mut state = AlertState::default();
        assert!(state.observe_down(1));
        state.level = AlertLevel::Down;
        state.announce_checked = Some(1_000);
        assert!(!state.reannounce_due(1_000 + REANNOUNCE_SECS - 1, REANNOUNCE_SECS));
        assert!(state.reannounce_due(1_000 + REANNOUNCE_SECS, REANNOUNCE_SECS));
        // Seen delivered: nothing left to watch.
        state.announce_checked = None;
        assert!(!state.reannounce_due(i64::MAX, REANNOUNCE_SECS));
        // The outage over, whatever was owed is dropped with it.
        state.announce_checked = Some(1_000);
        state.outage_ended(Some(1));
        assert_eq!(state.announce_checked, None);
        state.announce_checked = Some(1_000);
        state.observe_up();
        assert_eq!(state.announce_checked, None);
        // A resumed outage was announced by the previous run.
        assert_eq!(AlertState::resumed_down(2).announce_checked, None);
    }

    #[test]
    fn stagger_offset_is_stable_and_bounded() {
        let minute = std::time::Duration::from_mins(1);
        // Same id, same phase - across restarts and config reloads.
        assert_eq!(stagger_offset("api", minute), stagger_offset("api", minute));
        // Different ids should generally land on different phases.
        assert_ne!(stagger_offset("api", minute), stagger_offset("db", minute));
        // Never past the interval, and capped at a minute for slow cadences.
        let five_secs = std::time::Duration::from_secs(5);
        assert!(stagger_offset("api", five_secs) < five_secs);
        let daily = std::time::Duration::from_hours(24);
        assert!(stagger_offset("api", daily) < minute);
    }

    #[test]
    fn a_local_only_down_is_asked_about_again_until_it_recovers() {
        let mut state = AlertState::default();
        assert!(state.observe_down(1));
        state.level = AlertLevel::Down;
        // A down the peers confirmed (or could not judge) is never re-asked.
        assert!(!state.reask_due(10_000));
        // A local-only one is, every LOCAL_ONLY_REASK_SECS.
        state.local_only_asked = Some(1_000);
        assert!(!state.reask_due(1_000 + LOCAL_ONLY_REASK_SECS - 1));
        assert!(state.reask_due(1_000 + LOCAL_ONLY_REASK_SECS));
        // Recovery ends it.
        assert!(state.observe_up());
        assert_eq!(state.local_only_asked, None);
    }

    /// A local-only down, then a daemon restart: the fresh monitor task seeds
    /// the fresh coalescer from the incident, so the recovery reaches the
    /// quiet channel only - not the usual one, which never got the down.
    #[tokio::test]
    async fn a_restart_keeps_a_local_only_recovery_quiet() {
        let (main_url, main) = crate::testing::webhook_sink().await;
        let (quiet_url, quiet) = crate::testing::webhook_sink().await;
        let config = Arc::new(
            crate::config::parse(&format!(
                r#"
                [page]
                [server]
                [alerts]
                notify_unconfirmed = ["quiet"]
                [[channels]]
                name = "main"
                type = "webhook"
                url = "{main_url}"
                [[channels]]
                name = "quiet"
                type = "webhook"
                url = "{quiet_url}"
                [[monitors]]
                id = "api"
                name = "API"
                target = "https://example.com"
                interval_secs = 60
                notify = ["main"]
                "#
            ))
            .unwrap(),
        );
        let store = Store::in_memory().await;
        // Before the restart: the down was local-only, recorded as such.
        let incident = db::insert_incident_start(&store, "api", None, None, None, &[], None, None)
            .await
            .unwrap();
        record_routing(&store, &config.monitors[0], Some(incident), true).await;
        assert_eq!(
            db::incident_local_only(&store, incident).await.unwrap(),
            Some(true)
        );

        // After it: a fresh coalescer, a fresh task resuming the incident.
        let client = crate::http::client(None).unwrap();
        let notifier = crate::notifications::shared(&config, &client);
        let (_config_tx, config_rx) = watch::channel(Arc::clone(&config));
        let (tx, rx) = mpsc::unbounded_channel();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let coalescer =
            crate::coalesce::spawn(config_rx.clone(), notifier, store.clone(), rx, shutdown_rx);
        db::mark_incident_taken(&store, incident, "quiet")
            .await
            .unwrap();
        // An ordinary incident does not ask the peers.
        let monitor = &config.monitors[0];
        let ordinary = db::insert_incident_start(&store, "web", None, None, None, &[], None, None)
            .await
            .unwrap();
        let web = Monitor {
            id: "web".to_owned(),
            ..monitor.clone()
        };
        let mut state = AlertState::resumed_down(3);
        resume_down(&store, &tx, &config_rx, &web, ordinary, &mut state).await;
        assert_eq!(state.local_only_asked, None);

        let mut state = resume(&store, &tx, &config_rx, monitor, Some(incident)).await;
        // Still local-only: the peers keep being asked.
        assert!(state.local_only_asked.is_some());

        assert!(state.observe_up());
        send_recovery(&tx, monitor, Some(incident), false);
        // Closing the inbox lets the coalescer finish what it received.
        drop(tx);
        coalescer.await.unwrap();
        drop(shutdown_tx);
        assert_eq!(crate::testing::events(&main), Vec::<String>::new());
        assert_eq!(crate::testing::events(&quiet), ["recovered"]);
        assert_eq!(quiet.lock().unwrap()[0]["local_only"], true);
    }

    /// While retrying, a check runs `retry_interval_secs` after the last;
    /// afterwards the monitor is back on the phase it started on.
    #[tokio::test(start_paused = true)]
    async fn retries_run_sooner_and_then_the_phase_comes_back() {
        let start = tokio::time::Instant::now() + Duration::from_secs(7);
        let mut cadence = Cadence::new(start, Duration::from_mins(5));
        cadence.tick().await;
        assert_eq!(tokio::time::Instant::now(), start);
        cadence.retry(Some(Duration::from_secs(20)));
        cadence.tick().await;
        assert_eq!(start.elapsed(), Duration::from_secs(20));
        cadence.retry(Some(Duration::from_secs(20)));
        cadence.tick().await;
        assert_eq!(start.elapsed(), Duration::from_secs(40));
        // Recovered (or confirmed): the next check is where it would have
        // been without the retries, and the interval goes on from there.
        cadence.retry(None);
        cadence.tick().await;
        assert_eq!(start.elapsed(), Duration::from_mins(5));
        cadence.retry(None);
        cadence.tick().await;
        assert_eq!(start.elapsed(), Duration::from_mins(10));
    }

    #[test]
    fn only_a_failure_short_of_the_threshold_is_retried() {
        let mut state = AlertState::default();
        assert!(state.confirming(3), "first failure of three");
        assert!(!state.observe_down(3));
        assert!(state.confirming(3), "second failure of three");
        assert!(!state.observe_down(3));
        assert!(!state.confirming(3), "the third confirms: no retry");
        assert!(state.observe_down(3));
        state.level = AlertLevel::Down;
        assert!(!state.confirming(3), "confirmed: back to the interval");
        // A threshold of one confirms on the first failure.
        assert!(!AlertState::default().confirming(1));
        // An outage that ended while muted: a new one is confirmed again.
        state.outage_ended(Some(1));
        assert!(state.confirming(3));
    }

    #[test]
    fn stagger_hash_is_fixed_across_toolchains() {
        // The published FNV-1a 64 test vectors: phases never move on upgrade.
        assert_eq!(fnv1a(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a(b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(fnv1a(b"foobar"), 0x8594_4171_f739_67e8);
    }

    #[test]
    fn event_phrase_formats_the_age() {
        assert_eq!(
            event_phrase("deploy api v2.3", 45),
            "deploy api v2.3, 45 s before"
        );
        assert_eq!(
            event_phrase("deploy api v2.3", 180),
            "deploy api v2.3, 3 min before"
        );
        assert_eq!(
            event_phrase("deploy api v2.3", 4380),
            "deploy api v2.3, 1 h 13 min before"
        );
        // A clock skew can't produce a negative age.
        assert_eq!(event_phrase("x", -5), "x, 0 s before");
    }

    #[test]
    fn alert_state_confirms_once_and_recovers_once() {
        let mut state = AlertState::default();
        assert!(!state.observe_down(2));
        assert!(state.observe_down(2), "threshold reached");
        state.level = AlertLevel::Down;
        assert!(!state.observe_down(2), "already announced");

        // A restarted task resumes the same state: no second down...
        let mut resumed = state;
        assert!(!resumed.observe_down(2));
        // ...and the recovery is still owed.
        assert!(resumed.observe_up());
        resumed.level = AlertLevel::Healthy;
        assert!(!resumed.observe_up());

        // Found mid-outage at startup: the same, from the open incident.
        let mut seeded = AlertState::resumed_down(2);
        assert!(!seeded.observe_down(2));
        assert!(seeded.observe_up());
    }

    #[test]
    fn a_down_after_a_muted_recovery_is_a_new_outage() {
        // Announced down, then silenced: an up tick closes the incident but
        // the muted loop skips `observe_up`, so the level still reads Down.
        let mut state = AlertState::resumed_down(2);
        state.outage_ended(Some(1));
        // The service fails again once the silence is over: the streak
        // restarts from zero and confirms a new outage at the threshold.
        assert!(!state.observe_down(2), "anti-flap threshold still applies");
        assert!(state.observe_down(2), "second outage is announced");
        state.level = AlertLevel::Down;
        assert!(!state.observe_down(2), "and only once");
        assert!(state.observe_up(), "its recovery is owed");

        // Without a second failure, the muted recovery is still announced
        // by the first unmuted healthy tick, and nothing stays armed.
        let mut state = AlertState::resumed_down(2);
        state.outage_ended(Some(1));
        assert!(state.observe_up());
        state.level = AlertLevel::Healthy;
        assert!(!state.observe_down(2));
    }

    /// A push monitor ticking every two seconds with a threshold of 1, wired to a
    /// test coalescer inbox.
    fn push_task(
        store: &Store,
        config: &watch::Receiver<Arc<Config>>,
        alerts: &mpsc::UnboundedSender<AlertMsg>,
        cell: &AlertCell,
        shutdown: &watch::Receiver<bool>,
    ) -> JoinHandle<()> {
        monitor_task(0, store, config, alerts, cell, shutdown)
    }

    /// The task of the config's `index`-th monitor, wired to a test
    /// coalescer inbox.
    fn monitor_task(
        index: usize,
        store: &Store,
        config: &watch::Receiver<Arc<Config>>,
        alerts: &mpsc::UnboundedSender<AlertMsg>,
        cell: &AlertCell,
        shutdown: &watch::Receiver<bool>,
    ) -> JoinHandle<()> {
        task_reannouncing(
            index,
            store,
            config,
            alerts,
            cell,
            shutdown,
            REANNOUNCE_SECS,
        )
    }

    /// [`monitor_task`] with the re-announcement delay of the test's choosing.
    fn task_reannouncing(
        index: usize,
        store: &Store,
        config: &watch::Receiver<Arc<Config>>,
        alerts: &mpsc::UnboundedSender<AlertMsg>,
        cell: &AlertCell,
        shutdown: &watch::Receiver<bool>,
        reannounce_secs: i64,
    ) -> JoinHandle<()> {
        let client = crate::http::client(None).expect("client");
        let monitor = config.borrow().monitors[index].clone();
        spawn_monitor(
            monitor,
            config.clone(),
            MonitorDeps {
                store: store.clone(),
                mqtt: Arc::default(),
                client: client.clone(),
                confirm_client: client.clone(),
                alerts: alerts.clone(),
                last_tick: Arc::new(AtomicU64::new(0)),
                connectivity: Connectivity::online(config.clone(), store.clone()),
                alert_state: cell.clone(),
                reannounce_secs,
            },
            shutdown.clone(),
        )
    }

    /// The next alert within `wait`, as `("down" | "recovered", id)`.
    async fn next_alert(
        rx: &mut mpsc::UnboundedReceiver<AlertMsg>,
        wait: Duration,
    ) -> Option<(&'static str, String)> {
        let next = async {
            loop {
                match rx.recv().await? {
                    AlertMsg::Down(alert) => return Some(("down", alert.id)),
                    AlertMsg::Recovered(alert) => return Some(("recovered", alert.id)),
                    AlertMsg::Reminder(alert) => return Some(("reminder", alert.id)),
                    AlertMsg::Degraded(alert) => return Some(("degraded", alert.id)),
                    AlertMsg::Burn(alert) => return Some(("burn", alert.id)),
                    // Said to the coalescer only.
                    AlertMsg::Ended { .. } | AlertMsg::Resumed(_) => {}
                }
            }
        };
        tokio::time::timeout(wait, next).await.ok().flatten()
    }

    /// A down that no channel took - every one failed, or its queue was
    /// full - is sent again while the outage lasts, on the same incident,
    /// and no more once a channel has taken it.
    #[tokio::test]
    async fn a_down_nobody_took_is_sent_again_until_a_channel_takes_it() {
        let store = Store::in_memory().await;
        let config = crate::config::parse(
            r#"
            [page]
            [server]
            [alerts]
            fail_threshold = 1
            [[monitors]]
            id = "job"
            name = "Job"
            kind = "push"
            allow_unauthenticated = true
            interval_secs = 1
            "#,
        )
        .expect("config");
        let (_config_tx, config_rx) = watch::channel(Arc::new(config));
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        let (alerts_tx, mut alerts_rx) = mpsc::unbounded_channel();
        let cell = AlertCell::default();
        db::insert_push(
            &store,
            "job",
            CheckStatus::Down,
            None,
            Some("backup failed"),
        )
        .await
        .unwrap();
        // Two seconds instead of ten minutes.
        let task = task_reannouncing(0, &store, &config_rx, &alerts_tx, &cell, &shutdown_rx, 2);
        let down = Some(("down", "job".to_owned()));
        assert_eq!(
            next_alert(&mut alerts_rx, Duration::from_secs(5)).await,
            down
        );
        let incident = db::find_open_incident(&store, "job")
            .await
            .unwrap()
            .expect("an open incident");

        // Nothing here delivers it: it comes again, and again, on the same
        // incident.
        assert_eq!(
            next_alert(&mut alerts_rx, Duration::from_secs(6)).await,
            down
        );
        assert_eq!(
            next_alert(&mut alerts_rx, Duration::from_secs(6)).await,
            down
        );
        assert_eq!(
            db::find_open_incident(&store, "job").await.unwrap(),
            Some(incident)
        );

        // A channel takes it: said, and not said again.
        db::mark_incident_notified(&store, incident).await.unwrap();
        // One may already be on its way from before the mark.
        while next_alert(&mut alerts_rx, Duration::from_secs(4))
            .await
            .is_some()
        {}
        assert_eq!(
            next_alert(&mut alerts_rx, Duration::from_secs(5)).await,
            None
        );

        // The recovery is still owed, once.
        db::insert_push(&store, "job", CheckStatus::Up, None, None)
            .await
            .unwrap();
        assert_eq!(
            next_alert(&mut alerts_rx, Duration::from_secs(5)).await,
            Some(("recovered", "job".to_owned()))
        );
        task.abort();
    }

    /// An outage that lasts is reminded of every `repeat_alert_secs`, its
    /// clock kept in the database; a silence holds the reminders back (one
    /// is due when it ends, not a backlog), and a recovery stops them.
    #[tokio::test]
    async fn a_lasting_outage_is_reminded_of_until_it_recovers() {
        let port = closed_port().await;
        let mut config = tcp_config(port);
        config.alerts.repeat_alert_secs = 2;
        let store = Store::in_memory().await;
        let (_config_tx, config_rx) = watch::channel(Arc::new(config));
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        let (alerts_tx, mut alerts_rx) = mpsc::unbounded_channel();
        let task = monitor_task(
            0,
            &store,
            &config_rx,
            &alerts_tx,
            &AlertCell::default(),
            &shutdown_rx,
        );
        assert_eq!(
            next_alert(&mut alerts_rx, Duration::from_secs(5)).await,
            Some(("down", "svc".to_owned()))
        );
        let reminder = Some(("reminder", "svc".to_owned()));
        assert_eq!(
            next_alert(&mut alerts_rx, Duration::from_secs(4)).await,
            reminder
        );
        assert!(
            db::meta_get(&store, &reminded_key("svc"))
                .await
                .unwrap()
                .is_some()
        );

        // Silenced for four seconds: nothing, then one reminder.
        let now = jiff::Timestamp::now().as_second();
        db::insert_silence(&store, "svc", now + 4, None)
            .await
            .unwrap();
        assert_eq!(
            next_alert(&mut alerts_rx, Duration::from_secs(3)).await,
            None
        );
        assert_eq!(
            next_alert(&mut alerts_rx, Duration::from_secs(4)).await,
            reminder
        );

        let _listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
            .await
            .expect("the port is free again");
        let mut next = next_alert(&mut alerts_rx, Duration::from_secs(4)).await;
        if next == reminder {
            // Due on the tick before the port opened.
            next = next_alert(&mut alerts_rx, Duration::from_secs(4)).await;
        }
        assert_eq!(next, Some(("recovered", "svc".to_owned())));
        assert_eq!(
            next_alert(&mut alerts_rx, Duration::from_secs(3)).await,
            None
        );
        assert_eq!(
            db::meta_get(&store, &reminded_key("svc")).await.unwrap(),
            None
        );
        task.abort();
    }

    /// Checked every ten minutes or more, a monitor has a look at its down's
    /// delivery due at every check: it must not take the reminder's place.
    #[tokio::test]
    async fn a_look_due_at_every_check_does_not_hold_reminders_back() {
        let port = closed_port().await;
        let mut config = tcp_config(port);
        config.alerts.repeat_alert_secs = 2;
        let store = Store::in_memory().await;
        let (_config_tx, config_rx) = watch::channel(Arc::new(config));
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        let (alerts_tx, mut alerts_rx) = mpsc::unbounded_channel();
        let cell = AlertCell::default();
        let task = task_reannouncing(0, &store, &config_rx, &alerts_tx, &cell, &shutdown_rx, 0);
        assert_eq!(
            next_alert(&mut alerts_rx, Duration::from_secs(5)).await,
            Some(("down", "svc".to_owned()))
        );
        // Taken by a channel: nothing to send again.
        let incident = db::find_open_incident(&store, "svc").await.unwrap();
        db::mark_incident_taken(&store, incident.unwrap(), "hook")
            .await
            .unwrap();
        let mut next = next_alert(&mut alerts_rx, Duration::from_secs(5)).await;
        while next == Some(("down", "svc".to_owned())) {
            // Looked at before it was marked.
            next = next_alert(&mut alerts_rx, Duration::from_secs(5)).await;
        }
        assert_eq!(next, Some(("reminder", "svc".to_owned())));
        task.abort();
    }

    #[tokio::test]
    async fn restarted_monitor_task_keeps_its_alert_state() {
        let store = Store::in_memory().await;
        let config = crate::config::parse(
            r#"
            [page]
            [server]
            [alerts]
            fail_threshold = 1
            [[monitors]]
            id = "job"
            name = "Job"
            kind = "push"
            allow_unauthenticated = true
            interval_secs = 2
            "#,
        )
        .expect("config");
        let (_config_tx, config_rx) = watch::channel(Arc::new(config));
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        let (alerts_tx, mut alerts_rx) = mpsc::unbounded_channel();
        let cell = AlertCell::default();

        // The job reports a failure: confirmed down, announced once.
        db::insert_push(
            &store,
            "job",
            CheckStatus::Down,
            None,
            Some("backup failed"),
        )
        .await
        .unwrap();
        let task = push_task(&store, &config_rx, &alerts_tx, &cell, &shutdown_rx);
        assert_eq!(
            next_alert(&mut alerts_rx, Duration::from_secs(5)).await,
            Some(("down", "job".to_owned()))
        );

        // The daemon stops before that alert reached a channel (nothing here
        // delivers it): the next start finds an open incident that was never
        // announced, and announces it instead of only its recovery.
        task.abort();
        let cell = AlertCell::default();
        let task = push_task(&store, &config_rx, &alerts_tx, &cell, &shutdown_rx);
        assert_eq!(
            next_alert(&mut alerts_rx, Duration::from_secs(5)).await,
            Some(("down", "job".to_owned()))
        );
        // This time a channel takes it.
        let incident = db::find_open_incident(&store, "job")
            .await
            .unwrap()
            .expect("still the same open incident");
        db::mark_incident_notified(&store, incident).await.unwrap();

        // A config edit restarts the task while still down: no second alert.
        task.abort();
        let task = push_task(&store, &config_rx, &alerts_tx, &cell, &shutdown_rx);
        assert_eq!(
            next_alert(&mut alerts_rx, Duration::from_secs(3)).await,
            None
        );

        // A daemon restart (no state carried over) seeds it from the open
        // incident instead: still no second alert.
        task.abort();
        let fresh = AlertCell::default();
        let task = push_task(&store, &config_rx, &alerts_tx, &fresh, &shutdown_rx);
        assert_eq!(
            next_alert(&mut alerts_rx, Duration::from_secs(3)).await,
            None
        );

        // The job recovers: the recovery is announced, exactly once.
        db::insert_push(&store, "job", CheckStatus::Up, None, None)
            .await
            .unwrap();
        assert_eq!(
            next_alert(&mut alerts_rx, Duration::from_secs(5)).await,
            Some(("recovered", "job".to_owned()))
        );
        // Still reporting: its deadline is looked at on the second, so the
        // two-second interval would otherwise run out within the wait.
        db::insert_push(&store, "job", CheckStatus::Up, None, None)
            .await
            .unwrap();
        assert_eq!(
            next_alert(&mut alerts_rx, Duration::from_millis(1500)).await,
            None
        );
        task.abort();
    }

    /// A push job checked every second, confirmed on its first report.
    fn reporting_job() -> Config {
        crate::config::parse(
            r#"
            [page]
            [server]
            [alerts]
            fail_threshold = 1
            alert_on_degraded = true
            [[monitors]]
            id = "job"
            name = "Job"
            kind = "push"
            allow_unauthenticated = true
            interval_secs = 1
            "#,
        )
        .expect("config")
    }

    /// An ad-hoc silence keeps a confirmed down from being sent at all.
    #[tokio::test]
    async fn a_silenced_down_is_not_sent() {
        let config = reporting_job();
        let store = Store::in_memory().await;
        let now = jiff::Timestamp::now().as_second();
        db::insert_silence(&store, "job", now + 3600, Some("migrating"))
            .await
            .unwrap();
        db::insert_push(&store, "job", CheckStatus::Down, None, Some("failed"))
            .await
            .unwrap();
        let (_config_tx, config_rx) = watch::channel(Arc::new(config));
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        let (alerts_tx, mut alerts_rx) = mpsc::unbounded_channel();
        let task = push_task(
            &store,
            &config_rx,
            &alerts_tx,
            &AlertCell::default(),
            &shutdown_rx,
        );
        assert_eq!(
            next_alert(&mut alerts_rx, Duration::from_secs(3)).await,
            None
        );
        task.abort();
    }

    /// A recovery closes the outage's incident; a job that reports itself
    /// degraded is announced as such when `alert_on_degraded` asks for it.
    #[tokio::test]
    async fn a_recovery_closes_its_incident_and_a_degraded_job_is_announced() {
        let config = reporting_job();
        let store = Store::in_memory().await;
        db::insert_push(&store, "job", CheckStatus::Down, None, Some("failed"))
            .await
            .unwrap();
        let (_config_tx, config_rx) = watch::channel(Arc::new(config));
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        let (alerts_tx, mut alerts_rx) = mpsc::unbounded_channel();
        let task = push_task(
            &store,
            &config_rx,
            &alerts_tx,
            &AlertCell::default(),
            &shutdown_rx,
        );
        assert_eq!(
            next_alert(&mut alerts_rx, Duration::from_secs(5)).await,
            Some(("down", "job".to_owned()))
        );
        assert!(
            db::find_open_incident(&store, "job")
                .await
                .unwrap()
                .is_some()
        );

        db::insert_push(&store, "job", CheckStatus::Up, None, None)
            .await
            .unwrap();
        assert_eq!(
            next_alert(&mut alerts_rx, Duration::from_secs(5)).await,
            Some(("recovered", "job".to_owned()))
        );
        assert_eq!(db::find_open_incident(&store, "job").await.unwrap(), None);

        db::insert_push(&store, "job", CheckStatus::Degraded, None, Some("slow run"))
            .await
            .unwrap();
        assert_eq!(
            next_alert(&mut alerts_rx, Duration::from_secs(5)).await,
            Some(("degraded", "job".to_owned()))
        );
        task.abort();
    }

    /// A local port nothing listens on: a target that fails at once.
    async fn closed_port() -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        listener.local_addr().unwrap().port()
    }

    /// Two monitors on the same dead target, one with `fail_threshold = 1`:
    /// it is confirmed on its first failed check, while its neighbour waits
    /// for the global three.
    #[tokio::test]
    async fn a_monitor_with_its_own_threshold_does_not_wait_for_the_global_one() {
        let port = closed_port().await;
        let config = crate::config::parse(&format!(
            r#"
            [page]
            [server]
            [[monitors]]
            id = "strict"
            name = "Strict"
            target = "http://127.0.0.1:{port}"
            interval_secs = 2
            fail_threshold = 1
            [[monitors]]
            id = "lenient"
            name = "Lenient"
            target = "http://127.0.0.1:{port}"
            interval_secs = 2
            "#
        ))
        .expect("config");
        let (_config_tx, config_rx) = watch::channel(Arc::new(config));
        assert_eq!(alert_settings(&config_rx, "strict").0, 1);
        assert_eq!(alert_settings(&config_rx, "lenient").0, 3);

        let store = Store::in_memory().await;
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        let (alerts_tx, mut alerts_rx) = mpsc::unbounded_channel();
        let tasks = [0, 1].map(|index| {
            monitor_task(
                index,
                &store,
                &config_rx,
                &alerts_tx,
                &AlertCell::default(),
                &shutdown_rx,
            )
        });

        // Each down alert, with the failed checks its monitor had by then.
        let mut failures = std::collections::HashMap::new();
        while failures.len() < 2 {
            let (event, id) = next_alert(&mut alerts_rx, Duration::from_secs(20))
                .await
                .expect("both monitors are down");
            assert_eq!(event, "down");
            let checks = db::recent_checks(&store, &id, 10).await.unwrap().len();
            failures.insert(id, checks);
        }
        for task in tasks {
            task.abort();
        }
        assert!(
            failures["strict"] < 3,
            "waited for the global: {failures:?}"
        );
        assert!(failures["lenient"] >= 3, "did not wait: {failures:?}");
    }

    /// A failure short of the threshold is checked again after
    /// `retry_interval_secs`, not a whole interval later.
    #[tokio::test]
    async fn an_unconfirmed_failure_is_checked_again_after_the_retry_interval() {
        let port = closed_port().await;
        let config = crate::config::parse(&format!(
            r#"
            [page]
            [server]
            [[monitors]]
            id = "retry"
            name = "Retry"
            kind = "tcp"
            target = "127.0.0.1:{port}"
            interval_secs = 3600
            timeout_secs = 1
            probe_retries = 0
            fail_threshold = 3
            retry_interval_secs = 1
            "#
        ))
        .expect("config");
        let (_config_tx, config_rx) = watch::channel(Arc::new(config));
        let store = Store::in_memory().await;
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        let (alerts_tx, mut alerts_rx) = mpsc::unbounded_channel();
        let task = monitor_task(
            0,
            &store,
            &config_rx,
            &alerts_tx,
            &AlertCell::default(),
            &shutdown_rx,
        );
        // Three checks in seconds, not hours (the first is phase-shifted by
        // at most a minute, see `stagger_offset`).
        let offset = stagger_offset("retry", Duration::from_hours(1));
        assert_eq!(
            next_alert(&mut alerts_rx, offset + Duration::from_secs(10)).await,
            Some(("down", "retry".to_owned()))
        );
        task.abort();
    }

    /// One tcp monitor on `port`, checked every second and confirmed down
    /// on its first failed check.
    fn tcp_config(port: u16) -> Config {
        crate::config::parse(&format!(
            r#"
            [page]
            [server]
            [alerts]
            fail_threshold = 1
            [[monitors]]
            id = "svc"
            name = "Svc"
            kind = "tcp"
            target = "127.0.0.1:{port}"
            interval_secs = 1
            timeout_secs = 1
            probe_retries = 0
            "#
        ))
        .expect("config")
    }

    /// Plan a window for `svc` through the API's own door, from `offset`
    /// seconds from now, for `secs` seconds.
    async fn plan_window(store: &Store, config: &Config, offset: i64, secs: u32) {
        let now = jiff::Timestamp::now().as_second();
        crate::planned::plan(
            store,
            config,
            crate::planned::Plan {
                monitors: Some("svc"),
                starts_at: Some(&(now + offset).to_string()),
                duration: &format!("{secs}s"),
                reason: "kernel reboot",
                ..crate::planned::Plan::default()
            },
            now,
        )
        .await
        .expect("planned");
    }

    /// The host is not back when its window ends: the down that was muted
    /// all along is announced from that moment, once.
    #[tokio::test]
    async fn a_down_that_outlives_its_planned_window_is_announced_when_it_ends() {
        let config = tcp_config(closed_port().await);
        let store = Store::in_memory().await;
        // Under way, with a few seconds left.
        plan_window(&store, &config, -1, 5).await;
        let (_config_tx, config_rx) = watch::channel(Arc::new(config));
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        let (alerts_tx, mut alerts_rx) = mpsc::unbounded_channel();
        let task = monitor_task(
            0,
            &store,
            &config_rx,
            &alerts_tx,
            &AlertCell::default(),
            &shutdown_rx,
        );

        // Muted while the window lasts: checked, recorded down, not alerted,
        // and no incident opened.
        assert_eq!(
            next_alert(&mut alerts_rx, Duration::from_millis(2500)).await,
            None
        );
        let checks = db::recent_checks(&store, "svc", 10).await.unwrap();
        assert!(
            checks.iter().any(|check| check.status == CheckStatus::Down),
            "checks are still recorded: {checks:?}"
        );
        assert_eq!(db::find_open_incident(&store, "svc").await.unwrap(), None);

        // The window ends and the service is still down.
        assert_eq!(
            next_alert(&mut alerts_rx, Duration::from_secs(8)).await,
            Some(("down", "svc".to_owned()))
        );
        assert!(
            db::find_open_incident(&store, "svc")
                .await
                .unwrap()
                .is_some()
        );
        // Once.
        assert_eq!(
            next_alert(&mut alerts_rx, Duration::from_millis(2500)).await,
            None
        );
        task.abort();
    }

    /// The host came back before its window ended: nothing was announced
    /// going down, so nothing is when the window ends - no down, and no
    /// recovery of an outage nobody heard about.
    #[tokio::test]
    async fn a_monitor_back_before_its_planned_window_ends_is_never_announced() {
        let port = closed_port().await;
        let config = tcp_config(port);
        let store = Store::in_memory().await;
        plan_window(&store, &config, -1, 5).await;
        let (_config_tx, config_rx) = watch::channel(Arc::new(config));
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        let (alerts_tx, mut alerts_rx) = mpsc::unbounded_channel();
        let task = monitor_task(
            0,
            &store,
            &config_rx,
            &alerts_tx,
            &AlertCell::default(),
            &shutdown_rx,
        );

        // Down inside the window...
        assert_eq!(
            next_alert(&mut alerts_rx, Duration::from_millis(2200)).await,
            None
        );
        let checks = db::recent_checks(&store, "svc", 10).await.unwrap();
        assert!(checks.iter().any(|check| check.status == CheckStatus::Down));
        // ...and back before it ends.
        let _listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
            .await
            .expect("the port is free again");

        // Through the end of the window and well past it: silence.
        assert_eq!(
            next_alert(&mut alerts_rx, Duration::from_secs(7)).await,
            None
        );
        let checks = db::recent_checks(&store, "svc", 3).await.unwrap();
        assert!(
            checks.iter().all(|check| check.status == CheckStatus::Up),
            "{checks:?}"
        );
        assert_eq!(db::find_open_incident(&store, "svc").await.unwrap(), None);
        task.abort();
    }

    /// A window planned for later mutes nothing until it starts.
    #[tokio::test]
    async fn a_planned_window_that_has_not_started_mutes_nothing() {
        let config = tcp_config(closed_port().await);
        let store = Store::in_memory().await;
        plan_window(&store, &config, 3600, 600).await;
        let (_config_tx, config_rx) = watch::channel(Arc::new(config));
        assert!(!muted(&store, &config_rx, "svc").await);
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        let (alerts_tx, mut alerts_rx) = mpsc::unbounded_channel();
        let task = monitor_task(
            0,
            &store,
            &config_rx,
            &alerts_tx,
            &AlertCell::default(),
            &shutdown_rx,
        );
        assert_eq!(
            next_alert(&mut alerts_rx, Duration::from_secs(5)).await,
            Some(("down", "svc".to_owned()))
        );
        task.abort();
    }

    /// The cause of a down is an upstream that is down by its *own*
    /// threshold, whatever the symptom's is.
    #[tokio::test]
    async fn an_upstream_is_down_by_its_own_threshold() {
        let config = crate::config::parse(
            r#"
            [page]
            [server]
            [[monitors]]
            id = "db"
            name = "Database"
            kind = "tcp"
            target = "db.example.com:5432"
            interval_secs = 60
            fail_threshold = 1
            [[monitors]]
            id = "cache"
            name = "Cache"
            kind = "tcp"
            target = "cache.example.com:6379"
            interval_secs = 60
            fail_threshold = 5
            [[monitors]]
            id = "api"
            name = "API"
            target = "https://api.example.com"
            interval_secs = 60
            depends_on = ["db"]
            [[monitors]]
            id = "edge"
            name = "Edge"
            target = "https://edge.example.com"
            interval_secs = 60
            fail_threshold = 1
            depends_on = ["cache"]
            "#,
        )
        .expect("config");
        let store = Store::in_memory().await;
        let monitor = |id: &str| config.find_monitor(id).expect("configured").clone();
        // Failed checks, one per minute of the range (minutes ago).
        let fail = async |id: &'static str, minutes_ago: std::ops::Range<i64>| {
            let now = jiff::Timestamp::now().as_second();
            for ago in minutes_ago {
                sqlx::query("INSERT INTO checks (time, monitor_id, status) VALUES (?, ?, 0)")
                    .bind(now - ago * 60)
                    .bind(id)
                    .execute(store.fixture_pool())
                    .await
                    .unwrap();
            }
        };

        // One failed check: the database (threshold 1) is down, and is the
        // cause of the API, which itself waits for three.
        fail("db", 0..1).await;
        let (cause, impacted) = down_context(&config, &store, &monitor("api")).await;
        assert_eq!(cause, Some(("db".to_owned(), "Database".to_owned())));
        assert_eq!(impacted, Vec::<String>::new());

        // Three failed checks: the cache (threshold 5) is not down yet, so
        // it is not blamed by a symptom that confirms on its first failure.
        fail("cache", 0..3).await;
        let (cause, _) = down_context(&config, &store, &monitor("edge")).await;
        assert_eq!(cause, None);
        // Two more, and it is.
        fail("cache", 3..5).await;
        let (cause, _) = down_context(&config, &store, &monitor("edge")).await;
        assert_eq!(cause, Some(("cache".to_owned(), "Cache".to_owned())));
    }

    /// A healthy push monitor is looked at when a heartbeat comes, not at
    /// every polling period: dozens of periods go by here, and its latest
    /// heartbeat is read once at the start and once per heartbeat. The
    /// liveness beacon ticks on meanwhile. The task's own loop, with a short
    /// polling period, for a monitor whose alert state is at rest.
    #[tokio::test]
    async fn a_healthy_push_monitor_is_read_on_its_heartbeats_only() {
        let store = Store::in_memory().await;
        let config = crate::config::parse(
            r#"
            [page]
            [server]
            [[monitors]]
            id = "job"
            name = "Job"
            kind = "push"
            allow_unauthenticated = true
            interval_secs = 3600
            "#,
        )
        .expect("config");
        let monitor = config.monitors[0].clone();
        let MonitorKind::Push(spec) = &monitor.spec else {
            unreachable!("a push monitor")
        };
        db::insert_push(&store, "job", CheckStatus::Up, None, None)
            .await
            .unwrap();
        let every = Duration::from_millis(20);
        let mut driver =
            push::PushDriver::new(&store, &monitor, spec, every, Duration::ZERO, false).await;
        let last_tick = AtomicU64::new(0);
        let (_tx, rx) = watch::channel(Arc::new(config.clone()));
        let connectivity = Connectivity::online(rx, store.clone());
        let looks = async {
            loop {
                driver.wait(&last_tick).await;
                let outcome = driver
                    .evaluate(&store, &monitor, &connectivity)
                    .await
                    .expect("a heartbeat");
                driver.plan(&outcome, true);
            }
        };
        let heartbeats = async {
            for _ in 0..5 {
                tokio::time::sleep(Duration::from_millis(150)).await;
                db::insert_push(&store, "job", CheckStatus::Up, None, None)
                    .await
                    .unwrap();
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        };
        tokio::select! {
            () = looks => {}
            () = heartbeats => {}
        }
        // Polling would have read it at each of some 45 periods.
        let reads = reads(&store);
        assert!((2..=6).contains(&reads), "{reads} reads for 5 heartbeats");
        assert!(last_tick.load(Ordering::Relaxed) > 0, "the beacon stopped");
    }

    fn reads(store: &Store) -> u64 {
        store
            .heartbeat_reads
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// A healthy job's missing heartbeat is down on its deadline, with no
    /// look in between: nothing polls it, however short its interval.
    #[tokio::test]
    async fn a_missing_heartbeat_is_down_at_its_deadline_without_polling() {
        let store = Store::in_memory().await;
        let config = crate::config::parse(
            r#"
            [page]
            [server]
            [alerts]
            fail_threshold = 1
            [[monitors]]
            id = "job"
            name = "Job"
            kind = "push"
            allow_unauthenticated = true
            interval_secs = 3
            "#,
        )
        .expect("config");
        let (_config_tx, config_rx) = watch::channel(Arc::new(config));
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        let (alerts_tx, mut alerts_rx) = mpsc::unbounded_channel();
        db::insert_push(&store, "job", CheckStatus::Up, None, None)
            .await
            .unwrap();
        let pushed = std::time::Instant::now();
        let task = push_task(
            &store,
            &config_rx,
            &alerts_tx,
            &AlertCell::default(),
            &shutdown_rx,
        );
        assert_eq!(
            next_alert(&mut alerts_rx, Duration::from_secs(6)).await,
            Some(("down", "job".to_owned()))
        );
        // Late strictly after three seconds, counted from the stored second.
        let after = pushed.elapsed();
        assert!(
            after > Duration::from_secs(2) && after < Duration::from_secs(5),
            "{after:?}"
        );
        // The first look, and the one at the deadline.
        assert_eq!(reads(&store), 2);
        task.abort();
    }

    /// A burst of `status=down` pushes is looked at once per polling
    /// period (here the two-second interval), as polling did: it cannot
    /// confirm a threshold of 2 in less.
    #[tokio::test]
    async fn a_burst_of_down_pushes_does_not_speed_up_the_threshold() {
        let store = Store::in_memory().await;
        let config = crate::config::parse(
            r#"
            [page]
            [server]
            [alerts]
            fail_threshold = 2
            [[monitors]]
            id = "job"
            name = "Job"
            kind = "push"
            allow_unauthenticated = true
            interval_secs = 2
            "#,
        )
        .expect("config");
        let (_config_tx, config_rx) = watch::channel(Arc::new(config));
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        let (alerts_tx, mut alerts_rx) = mpsc::unbounded_channel();
        db::insert_push(&store, "job", CheckStatus::Up, None, None)
            .await
            .unwrap();
        let task = push_task(
            &store,
            &config_rx,
            &alerts_tx,
            &AlertCell::default(),
            &shutdown_rx,
        );
        // Healthy and looked at once, on its phase, before its deadline. What
        // follows proves nothing looked again meanwhile.
        let waiting = std::time::Instant::now();
        while reads(&store) == 0 {
            assert!(waiting.elapsed() < Duration::from_secs(5), "never looked");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let began = std::time::Instant::now();
        let alert = loop {
            db::insert_push(&store, "job", CheckStatus::Down, None, Some("failed"))
                .await
                .unwrap();
            if let Some(alert) = next_alert(&mut alerts_rx, Duration::from_millis(50)).await {
                break alert;
            }
            assert!(began.elapsed() < Duration::from_secs(8), "never confirmed");
        };
        assert_eq!(alert, ("down", "job".to_owned()));
        // Two looks a polling period apart, however many pushes came.
        assert!(
            began.elapsed() >= Duration::from_millis(1900),
            "{:?}",
            began.elapsed()
        );
        assert_eq!(reads(&store), 3);
        task.abort();
    }

    /// A monitor whose cause is down is not reminded of on its own: the
    /// cause's reminder speaks for it. That is read from the checks, so it
    /// holds after a restart, when nothing remembers which downs were
    /// folded. Once the cause is back, the monitor reminds for itself.
    #[tokio::test]
    async fn a_down_whose_cause_is_down_has_no_reminder_of_its_own() {
        let config = crate::config::parse(
            r#"
            [page]
            [server]
            [alerts]
            fail_threshold = 1
            [[monitors]]
            id = "db"
            name = "Database"
            kind = "tcp"
            target = "db.example.com:5432"
            interval_secs = 60
            [[monitors]]
            id = "api"
            name = "API"
            target = "https://api.example.com"
            interval_secs = 60
            depends_on = ["db"]
            "#,
        )
        .expect("config");
        let store = Store::in_memory().await;
        let monitor = |id: &str| config.find_monitor(id).expect("configured").clone();
        let outcome = Outcome::down(probe::FailureKind::Pushed, "boom".to_owned());
        let (alerts_tx, mut alerts_rx) = mpsc::unbounded_channel();
        let check = async |status: i64| {
            sqlx::query("INSERT INTO checks (time, monitor_id, status) VALUES (?, 'db', ?)")
                .bind(jiff::Timestamp::now().as_second() + status)
                .bind(status)
                .execute(store.fixture_pool())
                .await
                .unwrap();
        };

        check(0).await;
        remind_down(&config, &store, &alerts_tx, &monitor("api"), &outcome, None).await;
        assert!(alerts_rx.try_recv().is_err(), "the cause speaks for it");
        // The cause itself is reminded of, with what it takes down.
        remind_down(&config, &store, &alerts_tx, &monitor("db"), &outcome, None).await;
        match alerts_rx.try_recv() {
            Ok(AlertMsg::Reminder(alert)) => {
                assert_eq!(
                    (alert.id.as_str(), &alert.impacted[..]),
                    ("db", &["API".to_owned()][..])
                );
            }
            _ => panic!("a reminder for the cause"),
        }

        // The database is back, the API still down: its own reminder.
        check(1).await;
        remind_down(&config, &store, &alerts_tx, &monitor("api"), &outcome, None).await;
        assert!(matches!(
            alerts_rx.try_recv(),
            Ok(AlertMsg::Reminder(alert)) if alert.id == "api" && alert.cause_name.is_none()
        ));
    }

    /// Two failures, a silence, one failure: not three in a row.
    #[test]
    fn a_silence_breaks_the_failure_streak() {
        let mut state = AlertState::default();
        assert!(!state.observe_down(3));
        assert!(!state.observe_down(3));
        state.muted();
        assert!(!state.observe_down(3), "confirmed by failures of before");
        assert!(!state.observe_down(3));
        assert!(state.observe_down(3));

        let mut state = AlertState::default();
        assert!(!state.observe_degraded(2));
        state.muted();
        assert!(!state.observe_degraded(2));
        // An outage announced before the silence stays announced.
        let mut state = AlertState::resumed_down(3);
        state.muted();
        assert!(!state.observe_down(3));
        assert!(state.observe_up());
    }

    /// A clock set back does not postpone the looks by as much.
    #[test]
    fn a_look_is_due_when_the_clock_went_back() {
        assert!(!look_due(1_000, 1_000, 600));
        assert!(!look_due(1_599, 1_000, 600));
        assert!(look_due(1_600, 1_000, 600));
        assert!(look_due(999, 1_000, 600));
    }

    /// The host freezes for a while: the check that was due runs at once, the
    /// next one on the monitor's own phase again.
    #[tokio::test(start_paused = true)]
    async fn a_monitor_keeps_its_phase_through_a_freeze() {
        let start = tokio::time::Instant::now() + Duration::from_secs(7);
        let mut cadence = Cadence::new(start, Duration::from_mins(1));
        cadence.tick().await;
        tokio::time::advance(Duration::from_secs(605)).await;
        cadence.tick().await;
        assert_eq!(start.elapsed(), Duration::from_secs(605));
        cadence.tick().await;
        assert_eq!(start.elapsed(), Duration::from_mins(11));
    }

    /// A local-only down the peers no longer contradict is unannounced until
    /// a usual channel takes it, so it is sent again if they all fail.
    #[tokio::test]
    async fn a_local_down_confirmed_later_is_unannounced_again() {
        let config = tcp_config(1);
        let store = Store::in_memory().await;
        let incident = db::insert_incident_start(&store, "svc", None, None, None, &[], None, None)
            .await
            .unwrap();
        db::set_incident_local_only(&store, incident, true)
            .await
            .unwrap();
        db::mark_incident_taken(&store, incident, "quiet")
            .await
            .unwrap();
        let (alerts, mut inbox) = mpsc::unbounded_channel();
        let still_local = reconfirm_local_down(
            &config,
            &store,
            &crate::http::client(None).unwrap(),
            &alerts,
            &config.monitors[0],
            &Outcome::down(probe::FailureKind::ConnectionFailed, "refused".to_owned()),
            Some(incident),
        )
        .await;
        assert!(!still_local, "no peer sees it up");
        assert!(unannounced(&store, "svc", incident).await);
        assert_eq!(
            next_alert(&mut inbox, Duration::from_secs(1)).await,
            Some(("down", "svc".to_owned()))
        );
        // The quiet channel is still owed its recovery.
        let owed = db::recovery_owed(&store, incident).await.unwrap();
        assert_eq!(owed, Some(vec!["quiet".to_owned()]));
    }

    /// Local-only at first and taken by nobody, then sent again as a real down:
    /// a restart must not take it for local-only, and send it a third time.
    #[tokio::test]
    async fn a_down_sent_again_as_a_real_one_is_recorded_so() {
        let config = tcp_config(1);
        let store = Store::in_memory().await;
        let incident = db::insert_incident_start(&store, "svc", None, None, None, &[], None, None)
            .await
            .unwrap();
        db::set_incident_local_only(&store, incident, true)
            .await
            .unwrap();
        let (alerts, _inbox) = mpsc::unbounded_channel();
        let local_only = confirm_down(
            &config,
            &store,
            &crate::http::client(None).unwrap(),
            &alerts,
            &config.monitors[0],
            &Outcome::down(probe::FailureKind::ConnectionFailed, "refused".to_owned()),
            &mut Some(incident),
            true,
        )
        .await;
        assert!(!local_only, "no peer sees it up");
        let recorded = db::incident_local_only(&store, incident).await.unwrap();
        assert_eq!(recorded, Some(false));
    }

    /// A recovery is tried for a day in all, restarts included; one never sent
    /// (held back by a silence) still is, however old.
    #[tokio::test]
    async fn a_recovery_is_given_up_across_restarts() {
        let config = Arc::new(tcp_config(1));
        let monitor = &config.monitors[0];
        let (_config_tx, config_rx) = watch::channel(Arc::clone(&config));
        let store = Store::in_memory().await;
        let incident = db::insert_incident_start(&store, "svc", None, None, None, &[], None, None)
            .await
            .unwrap();
        db::mark_incident_taken(&store, incident, "hook")
            .await
            .unwrap();
        db::update_incident_end(&store, incident).await.unwrap();
        let (alerts, _inbox) = mpsc::unbounded_channel();
        let resumed = async || resume(&store, &alerts, &config_rx, monitor, None).await;
        assert_eq!(resumed().await.ended, Some(incident), "never sent");

        let now = jiff::Timestamp::now().as_second();
        save_recovery_sent(&store, "svc", Some((incident, now - 3600))).await;
        assert_eq!(resumed().await.ended, Some(incident), "an hour old");
        // Another incident's says nothing of this one.
        let long_ago = now - RECOVERY_RETRY_SECS;
        save_recovery_sent(&store, "svc", Some((incident + 1, long_ago))).await;
        assert_eq!(resumed().await.ended, Some(incident));
        save_recovery_sent(&store, "svc", Some((incident, long_ago))).await;
        assert_eq!(resumed().await, AlertState::default(), "given up");
        let owed = db::recovery_owed(&store, incident).await.unwrap();
        assert_eq!(owed, Some(Vec::new()));
    }

    /// How long a topic was waited for outlives a restart, for that topic.
    #[tokio::test]
    async fn the_wait_for_a_topic_outlives_a_restart() {
        let store = Store::in_memory().await;
        let waited = Duration::from_secs(5_000);
        save_mqtt_waited(&store, "m", "site a/temp", waited).await;
        assert_eq!(load_mqtt_waited(&store, "m", "site a/temp").await, waited);
        assert!(load_mqtt_waited(&store, "m", "other").await.is_zero());
        save_mqtt_waited(&store, "m", "site a/temp", Duration::ZERO).await;
        assert!(load_mqtt_waited(&store, "m", "site a/temp").await.is_zero());
        assert!(!worth_saving(waited, waited + Duration::from_secs(5)));
        assert!(worth_saving(waited, Duration::ZERO));
    }

    /// The upstream pushed `status=down` once and alerted: it is the cause,
    /// though the history holds a single failure.
    #[tokio::test]
    async fn an_upstream_with_an_open_incident_is_the_cause() {
        let config = cascade("http://127.0.0.1:1/", 1);
        let store = Store::in_memory().await;
        db::insert_push(&store, "node", CheckStatus::Down, None, Some("failed"))
            .await
            .unwrap();
        let config = Config {
            alerts: crate::config::Alerts {
                fail_threshold: 3,
                ..config.alerts.clone()
            },
            ..config
        };
        let mut api = config.find_monitor("api").unwrap().clone();
        api.depends_on = Some(vec!["node".to_owned()]);
        let mut config = config;
        *config.monitors.iter_mut().find(|m| m.id == "api").unwrap() = api.clone();
        assert_eq!(down_context(&config, &store, &api).await.0, None);
        db::insert_incident_start(&store, "node", None, None, None, &[], None, None)
            .await
            .unwrap();
        let (cause, _) = down_context(&config, &store, &api).await;
        assert_eq!(cause, Some(("node".to_owned(), "Node".to_owned())));
    }

    /// `nginx`, and what depends on it: `api` (tcp, on `api_port`) and `node` (a
    /// push monitor). Checked every second, confirmed on the first failure.
    fn cascade(url: &str, api_port: u16) -> Config {
        crate::config::parse(&format!(
            r#"
            [page]
            [server]
            [alerts]
            fail_threshold = 1
            group_window_secs = 1
            alert_on_degraded = true
            [[channels]]
            name = "hook"
            type = "webhook"
            url = "{url}"
            [[monitors]]
            id = "nginx"
            name = "Nginx"
            kind = "push"
            allow_unauthenticated = true
            interval_secs = 3
            [[monitors]]
            id = "api"
            name = "Api"
            kind = "tcp"
            target = "127.0.0.1:{api_port}"
            interval_secs = 1
            timeout_secs = 1
            probe_retries = 0
            depends_on = ["nginx"]
            [[monitors]]
            id = "node"
            name = "Node"
            kind = "push"
            allow_unauthenticated = true
            interval_secs = 3
            depends_on = ["nginx"]
            "#
        ))
        .expect("config")
    }

    /// The monitors' tasks and the coalescer over one database, as a daemon
    /// runs them.
    struct Daemon {
        shutdown: watch::Sender<bool>,
        tasks: Vec<JoinHandle<()>>,
        coalescer: JoinHandle<()>,
        _config: watch::Sender<Arc<Config>>,
    }

    impl Daemon {
        /// Start the monitors named in `ids`, looked at every second. A down
        /// or a recovery nobody took is sent again after two seconds.
        fn start(config: &Config, store: &Store, ids: &[&str]) -> Self {
            let config = Arc::new(config.clone());
            let client = crate::http::client(None).unwrap();
            let notifier = crate::notifications::shared(&config, &client);
            let (config_tx, config_rx) = watch::channel(Arc::clone(&config));
            let (shutdown, shutdown_rx) = watch::channel(false);
            let (alerts, inbox) = mpsc::unbounded_channel();
            let coalescer = crate::coalesce::spawn(
                config_rx.clone(),
                notifier,
                store.clone(),
                inbox,
                shutdown_rx.clone(),
            );
            let tasks = (0..config.monitors.len())
                .filter(|&index| ids.contains(&config.monitors[index].id.as_str()))
                .map(|index| {
                    let cell = AlertCell::default();
                    task_reannouncing(index, store, &config_rx, &alerts, &cell, &shutdown_rx, 2)
                })
                .collect();
            Self {
                shutdown,
                tasks,
                coalescer,
                _config: config_tx,
            }
        }

        async fn stop(self) {
            self.shutdown.send(true).unwrap();
            for task in self.tasks {
                task.await.unwrap();
            }
            self.coalescer.await.unwrap();
        }
    }

    /// The jobs behind the push monitors, each repeating the last status it
    /// was told to report.
    struct Jobs {
        store: Store,
        said: Arc<std::sync::Mutex<std::collections::HashMap<&'static str, CheckStatus>>>,
        task: JoinHandle<()>,
    }

    impl Jobs {
        fn new(store: &Store) -> Self {
            let said: Arc<std::sync::Mutex<std::collections::HashMap<&'static str, CheckStatus>>> =
                Arc::default();
            let (saying, to) = (Arc::clone(&said), store.clone());
            let task = tokio::spawn(async move {
                loop {
                    let all = saying.lock().unwrap().clone();
                    for (id, status) in all {
                        report(&to, id, status).await;
                    }
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
            });
            Self {
                store: store.clone(),
                said,
                task,
            }
        }

        async fn say(&self, id: &'static str, status: CheckStatus) {
            self.said.lock().unwrap().insert(id, status);
            report(&self.store, id, status).await;
        }
    }

    impl Drop for Jobs {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    async fn report(store: &Store, id: &str, status: CheckStatus) {
        db::insert_push(store, id, status, None, Some("said so"))
            .await
            .unwrap();
    }

    /// Wait until exactly `expected` was sent, then a little longer to see
    /// that nothing follows.
    async fn sent(posts: &crate::testing::Posts, expected: &[(&str, &str)], quiet_secs: u64) {
        let expected: Vec<(String, String)> = expected
            .iter()
            .map(|&(event, monitor)| (event.to_owned(), monitor.to_owned()))
            .collect();
        let started = std::time::Instant::now();
        while crate::testing::told(posts).len() < expected.len()
            && started.elapsed() < Duration::from_secs(30)
        {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        tokio::time::sleep(Duration::from_secs(quiet_secs)).await;
        assert_eq!(crate::testing::told(posts), expected);
    }

    /// Until the monitor's open incident is recorded as folded.
    async fn folded(store: &Store, id: &str) {
        let started = std::time::Instant::now();
        loop {
            if let Some(incident) = db::find_open_incident(store, id).await.unwrap()
                && db::incident_folded(store, incident).await.unwrap()
            {
                return;
            }
            assert!(started.elapsed() < Duration::from_secs(30), "never folded");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// `nginx` takes `api` down with it and comes back; `api` does not. It is
    /// announced then, and so is its recovery.
    #[tokio::test]
    async fn a_dependent_still_down_after_its_cause_alerts() {
        let (url, posts) = crate::testing::webhook_sink().await;
        let port = closed_port().await;
        let config = cascade(&url, port);
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
            .await
            .expect("the port is free");
        let store = Store::in_memory().await;
        let jobs = Jobs::new(&store);
        jobs.say("nginx", CheckStatus::Down).await;
        let daemon = Daemon::start(&config, &store, &["nginx", "api"]);
        sent(&posts, &[("down", "Nginx")], 0).await;
        // Its cause first: a dependent on a phase much ahead is sent alone.
        drop(listener);
        folded(&store, "api").await;
        sent(&posts, &[("down", "Nginx")], 2).await;

        jobs.say("nginx", CheckStatus::Up).await;
        let mut expected = vec![("down", "Nginx"), ("recovered", "Nginx"), ("down", "Api")];
        sent(&posts, &expected, 3).await;

        let _listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
            .await
            .expect("the port is free again");
        expected.push(("recovered", "Api"));
        sent(&posts, &expected, 1).await;
        daemon.stop().await;
    }

    /// Restarted during a cascade: the folded down stays folded and recovers
    /// in silence. Restarted once more with the cause gone meanwhile, the
    /// dependent that outlived it is announced.
    #[tokio::test]
    async fn a_restart_remembers_what_was_folded() {
        let (url, posts) = crate::testing::webhook_sink().await;
        let port = closed_port().await;
        let config = cascade(&url, port);
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
            .await
            .expect("the port is free");
        let store = Store::in_memory().await;
        let jobs = Jobs::new(&store);
        jobs.say("nginx", CheckStatus::Down).await;
        let daemon = Daemon::start(&config, &store, &["nginx", "api"]);
        sent(&posts, &[("down", "Nginx")], 0).await;
        // Its cause first: a dependent on a phase much ahead is sent alone.
        drop(listener);
        folded(&store, "api").await;
        sent(&posts, &[("down", "Nginx")], 0).await;
        daemon.stop().await;

        let daemon = Daemon::start(&config, &store, &["nginx", "api"]);
        sent(&posts, &[("down", "Nginx")], 4).await;
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
            .await
            .expect("the port is free again");
        sent(&posts, &[("down", "Nginx")], 3).await;
        drop(listener);
        folded(&store, "api").await;
        daemon.stop().await;

        jobs.say("nginx", CheckStatus::Up).await;
        let daemon = Daemon::start(&config, &store, &["nginx", "api"]);
        let expected = [("down", "Nginx"), ("recovered", "Nginx"), ("down", "Api")];
        let started = std::time::Instant::now();
        while posts.lock().unwrap().len() < 3 && started.elapsed() < Duration::from_secs(30) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        // Either may come first: the two are apart by a phase.
        let mut told = crate::testing::told(&posts);
        told.sort();
        let mut wanted: Vec<_> = expected
            .iter()
            .map(|&(event, name)| (event.to_owned(), name.to_owned()))
            .collect();
        wanted.sort();
        assert_eq!(told, wanted);
        daemon.stop().await;
    }

    /// The service recovers under a silence and the daemon restarts before it
    /// ends: the recovery is still sent, once. One every channel refuses is
    /// sent again until it is taken.
    #[tokio::test]
    async fn a_recovery_survives_a_restart_and_a_failing_channel() {
        let (url, posts, accepting) = crate::testing::webhook_switch().await;
        let config = cascade(&url, 1);
        let store = Store::in_memory().await;
        let jobs = Jobs::new(&store);
        jobs.say("nginx", CheckStatus::Down).await;
        let daemon = Daemon::start(&config, &store, &["nginx"]);
        sent(&posts, &[("down", "Nginx")], 0).await;
        let now = jiff::Timestamp::now().as_second();
        db::insert_silence(&store, "nginx", now + 3600, None)
            .await
            .unwrap();
        jobs.say("nginx", CheckStatus::Up).await;
        let started = std::time::Instant::now();
        while db::find_open_incident(&store, "nginx")
            .await
            .unwrap()
            .is_some()
        {
            assert!(started.elapsed() < Duration::from_secs(30), "never closed");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        daemon.stop().await;
        sent(&posts, &[("down", "Nginx")], 0).await;

        db::clear_silences(&store, now).await.unwrap();
        accepting.store(false, Ordering::SeqCst);
        let daemon = Daemon::start(&config, &store, &["nginx"]);
        sent(&posts, &[("down", "Nginx")], 6).await;
        accepting.store(true, Ordering::SeqCst);
        let expected = [("down", "Nginx"), ("recovered", "Nginx")];
        sent(&posts, &expected, 7).await;
        daemon.stop().await;
        let daemon = Daemon::start(&config, &store, &["nginx"]);
        jobs.say("nginx", CheckStatus::Up).await;
        sent(&posts, &[("down", "Nginx"), ("recovered", "Nginx")], 1).await;
        daemon.stop().await;
    }

    /// Folded down, then degraded, then up, with a restart in between: the
    /// degraded alert was sent, so its recovery is too.
    #[tokio::test]
    async fn a_folded_down_that_ends_degraded_announces_its_recovery() {
        let (url, posts) = crate::testing::webhook_sink().await;
        let config = cascade(&url, 1);
        let store = Store::in_memory().await;
        let jobs = Jobs::new(&store);
        jobs.say("nginx", CheckStatus::Down).await;
        jobs.say("node", CheckStatus::Down).await;
        let daemon = Daemon::start(&config, &store, &["nginx", "node"]);
        folded(&store, "node").await;
        sent(&posts, &[("down", "Nginx")], 0).await;
        jobs.say("node", CheckStatus::Degraded).await;
        sent(&posts, &[("down", "Nginx"), ("degraded", "Node")], 0).await;
        daemon.stop().await;

        // Not said again after a restart, and not forgotten.
        jobs.say("node", CheckStatus::Degraded).await;
        jobs.say("nginx", CheckStatus::Down).await;
        let daemon = Daemon::start(&config, &store, &["nginx", "node"]);
        sent(&posts, &[("down", "Nginx"), ("degraded", "Node")], 5).await;
        jobs.say("node", CheckStatus::Up).await;
        let started = std::time::Instant::now();
        let recovered = ("recovered".to_owned(), "Node".to_owned());
        while !crate::testing::told(&posts).contains(&recovered) {
            assert!(started.elapsed() < Duration::from_secs(30), "no recovery");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        daemon.stop().await;
    }
}
