//! Root-cause alert grouping: one notification per incident, not one per
//! affected monitor.
//!
//! Every down/recovered alert flows through here. Alerts from monitors with
//! no configured upstreams (`depends_on`) are roots: they go out immediately,
//! and their `impacted` list already names the blast radius. Monitors *with*
//! upstreams wait out a short grouping window: if any transitive upstream
//! alerted - before, or while they wait - the alert folds into that single
//! notification (suppressed), and so does its eventual recovery. Grouping is
//! keyed on the *configured* upstreams, not on the cause derived at
//! confirmation time: in a cascade the dependent often confirms a tick before
//! its upstream has enough recorded failures to be derivably down, and the
//! grouping must not lose that race. A monitor that recovers while still
//! queued was a flap inside the window: nothing is sent at all. Incident
//! *records* are written by the scheduler before alerts reach this point, so
//! the history stays complete whatever is folded here.
//!
//! A cause covers its dependents for as long as it is down, however late they
//! confirm. Once it is back, a dependent still down that nothing else covers
//! is an outage of its own, which nobody was told about: it is queued again,
//! long enough for one more check of its own, then sent.
//!
//! A *local-only* down (every peer that answered sees the target up) is not an
//! outage: it skips the grouping, covers nothing, and is flagged as such. It
//! goes to the monitor's own channels unless `alerts.notify_unconfirmed` names
//! quiet ones to take it instead (an empty list: nowhere, it is only
//! recorded) - a peer's answer alone never silences a down by default. If the
//! peers later confirm it, the real down follows as usual. A recovery goes to
//! whoever received a down: the usual channels, the quiet ones, or both.
//!
//! Who that was is kept on the incident (`recovery_owed`), channel by
//! channel, so it holds across a restart and for a channel that failed. The
//! degraded and burn-rate alerts are not grouped: they pass through for the
//! delivery queues, so a slow channel holds up no monitor's checks.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use hora_notify::{Dispatcher, Event};
use tokio::sync::{mpsc, watch};
use tokio::task::{JoinHandle, JoinSet};
use tracing::{error, info};

use crate::alert_once::{self, Watch};
use crate::config::Config;
use crate::db::{self, Store};
use crate::notifications::Notifiers;
use crate::topology;

/// One alert routed through the coalescer.
#[derive(Debug)]
pub enum AlertMsg {
    Down(DownAlert),
    /// A confirmed outage still lasts (`repeat_alert_secs`): the down
    /// again, sent where the down itself went (see `Coalescer::can_remind`).
    Reminder(DownAlert),
    /// The monitor passed a check: its outage is over, whether or not a
    /// recovery can be announced yet (muted, or only degraded so far). A
    /// down still queued is dropped, and nothing folds into it any more.
    Ended {
        id: String,
    },
    Recovered(RecoveredAlert),
    /// A daemon start found this outage in progress, already announced or
    /// settled: the memory the restart wiped.
    Resumed(ResumedDown),
    /// Up, but confirmed slow (`alerts.alert_on_degraded`).
    Degraded(DegradedAlert),
    /// The error budget is burning too fast.
    Burn(BurnAlert),
}

/// A confirmed-down alert, with its topology annotations resolved.
#[derive(Debug, Clone)]
pub struct DownAlert {
    pub id: String,
    pub name: String,
    pub error: Option<String>,
    /// Every transitive upstream id from the config: the grouping key.
    pub upstreams: Vec<String>,
    /// The nearest *derived-down* upstream's display name, for the message.
    pub cause_name: Option<String>,
    pub impacted: Vec<String>,
    pub notify: Option<Vec<String>>,
    /// Multi-vantage verdict, when peers were asked before this alert.
    pub vantage: Option<String>,
    /// Correlated event marker, when one was recorded shortly before the down
    /// ("deploy api v2.3, 3 min before").
    pub event: Option<String>,
    /// Down from this node only (see [`crate::mesh::confirm::DownVerdict`]).
    pub local_only: bool,
    /// The incident this down belongs to, marked announced once a channel
    /// takes the alert (or once it is settled without one, by design).
    pub incident: Option<i64>,
    /// A reminder: how long the outage has lasted (see [`AlertMsg::Reminder`]).
    pub down_for_secs: Option<u64>,
    /// The same down once more, because no channel had taken it: dropped if
    /// one has in the meantime.
    pub again: bool,
    /// How long this monitor needs to pass one more check: what it is given
    /// once its cause is back, before it is announced as down on its own.
    pub recheck_secs: u64,
}

/// A monitor is healthy again after something was announced.
#[derive(Debug, Clone)]
pub struct RecoveredAlert {
    pub id: String,
    pub name: String,
    pub notify: Option<Vec<String>>,
    /// The incident of the outage that ended, which knows the channels that
    /// were told of it.
    pub incident: Option<i64>,
    /// It was announced as degraded too: a recovery is due for that, even if
    /// the down itself was folded.
    pub degraded: bool,
}

/// An outage a daemon start took up again (see [`AlertMsg::Resumed`]).
#[derive(Debug)]
pub struct ResumedDown {
    pub alert: DownAlert,
    /// It was folded into its cause's alert: nobody was told.
    pub folded: bool,
    /// Its down was local-only: `Some(true)`, still; `Some(false)`, the peers
    /// confirmed it later and the usual down went out too.
    pub local_only: Option<bool>,
}

/// A monitor up but confirmed slow.
#[derive(Debug, Clone)]
pub struct DegradedAlert {
    pub id: String,
    pub name: String,
    pub latency_ms: Option<i64>,
    pub detail: Option<String>,
    pub notify: Option<Vec<String>>,
}

/// A monitor burning its error budget.
#[derive(Debug, Clone)]
pub struct BurnAlert {
    pub id: String,
    pub name: String,
    pub burn_rate_x10: i64,
    pub window: &'static str,
    pub exhausted_in_secs: Option<i64>,
    /// The fast alert, not the slow one.
    pub fast: bool,
    pub notify: Option<Vec<String>>,
}

/// Who receives a recovery: whoever received the down it ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Recipients {
    /// Nobody: the down was folded or dropped as a flap.
    Nobody,
    /// The monitor's own channels.
    Usual,
    /// Only where the local-only down went (see [`LocalOnlyRoute`]).
    Quiet,
    /// Both: a local-only down later confirmed by the peers.
    Both,
}

/// A local-only down announced (wherever [`LocalOnlyRoute`] sent it).
#[derive(Debug, Clone, Copy, Default)]
struct Quiet {
    /// The peers later confirmed it: the usual down went out too.
    confirmed: bool,
}

/// How often a down held back by a silence or a maintenance window that began
/// while it was queued is looked at again.
const HOLD_SECS: i64 = 30;

/// Sweep cadence with an empty queue; the driver wakes earlier for deadlines.
const IDLE_SWEEP: Duration = Duration::from_hours(1);

/// The grouping state machine, pure (time comes in as seconds of a clock that
/// never goes back) so the decision table is unit-testable without a runtime.
#[derive(Default)]
struct Coalescer {
    /// Symptom alerts waiting out the grouping window, one per monitor.
    pending: Vec<Pending>,
    /// Monitors down whose alert was sent or folded: anything caused by them
    /// folds too, until they are back.
    covered: HashSet<String>,
    /// The folded alerts by monitor id, kept to be sent should the monitor
    /// outlive its cause.
    folded: HashMap<String, DownAlert>,
    /// Monitors whose current down was not announced (folded, or over before
    /// its window ended): their recovery is not either.
    suppressed: HashSet<String>,
    /// Monitors whose current down was announced as local-only.
    quiet: HashMap<String, Quiet>,
    /// What the driver has to record on the incidents (see `settle`).
    settled: Vec<Settled>,
}

/// A change to record on an incident.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Settled {
    /// Its down was folded: settled without a notification.
    Folded(i64),
    /// Its folded down is sent after all: unannounced until a channel takes it.
    Released(i64),
}

struct Pending {
    deadline: i64,
    /// A symptom may wait once more for a cause that is itself still queued.
    requeued: bool,
    /// Folded once, its cause is back: waiting for one more check of its own.
    released: bool,
    alert: DownAlert,
}

impl Coalescer {
    /// Route a confirmed-down alert. `Some` = send it now.
    fn on_down(&mut self, alert: DownAlert, now: i64, window_secs: u64) -> Option<DownAlert> {
        // One place in the queue per monitor: a down sent again while the
        // first still waits (a window longer than the scheduler's patience)
        // takes its place, deadline included.
        let queued = self
            .pending
            .iter()
            .position(|pending| pending.alert.id == alert.id)
            .map(|position| self.pending.swap_remove(position));
        if alert.local_only {
            // Not an outage: no grouping wait, and it covers nothing - a
            // dependent's real down must not fold into it.
            self.quiet.insert(alert.id.clone(), Quiet::default());
            return Some(alert);
        }
        if let Some(quiet) = self.quiet.get_mut(&alert.id) {
            quiet.confirmed = true;
        }
        if alert.upstreams.is_empty() || window_secs == 0 {
            // A root (nothing above it in the topology), or grouping disabled:
            // send immediately. The impacted list already names the dependents
            // being folded.
            self.mark_sent(&alert.id);
            return Some(alert);
        }
        if self.covered_upstream(&alert) {
            self.fold(alert);
            return None;
        }
        let deadline = now.saturating_add(i64::try_from(window_secs).unwrap_or(i64::MAX));
        self.pending.push(match queued {
            Some(queued) => Pending { alert, ..queued },
            None => Pending {
                deadline,
                requeued: false,
                released: false,
                alert,
            },
        });
        None
    }

    /// Whether any of the alert's transitive upstreams is down and alerted
    /// (or folded), i.e. this alert is already covered by an incident.
    fn covered_upstream(&self, alert: &DownAlert) -> bool {
        alert
            .upstreams
            .iter()
            .any(|upstream| self.covered.contains(upstream))
    }

    /// The monitor is up again, muted or not: its queued down was a flap, and
    /// it explains nobody's outage any more. Whether its recovery is
    /// announced is [`Coalescer::on_recovered`]'s business, later.
    fn on_ended(&mut self, id: &str, now: i64) {
        if let Some(position) = self.pending.iter().position(|p| p.alert.id == id) {
            self.pending.swap_remove(position);
            self.suppressed.insert(id.to_owned());
        }
        self.folded.remove(id);
        self.covered.remove(id);
        self.release(now);
    }

    /// Route a recovery to whoever received the down: folded downs recover
    /// silently, a down still queued is dropped outright (a flap inside the
    /// window), and a local-only down recovers on the quiet channels only.
    fn on_recovered(&mut self, id: &str, now: i64) -> Recipients {
        self.on_ended(id, now);
        let quiet = self.quiet.remove(id);
        let usual = !self.suppressed.remove(id) && quiet.is_none_or(|quiet| quiet.confirmed);
        match (usual, quiet.is_some()) {
            (true, true) => Recipients::Both,
            (true, false) => Recipients::Usual,
            (false, true) => Recipients::Quiet,
            (false, false) => Recipients::Nobody,
        }
    }

    /// Queue again every folded down that nothing covers any more: its cause
    /// is back. Not sent at once - it usually comes back with its cause, at
    /// its own next check. It keeps covering its own dependents meanwhile.
    fn release(&mut self, now: i64) {
        let outliving: Vec<String> = self
            .folded
            .iter()
            .filter(|(_, alert)| !self.covered_upstream(alert))
            .map(|(id, _)| id.clone())
            .collect();
        for id in outliving {
            if let Some(alert) = self.folded.remove(&id) {
                info!(monitor = %id, "its cause is back: down on its own unless its next check passes");
                self.queue_released(alert, now);
            }
        }
    }

    fn queue_released(&mut self, mut alert: DownAlert, now: i64) {
        // Whatever caused it then does not any more.
        alert.cause_name = None;
        let recheck = i64::try_from(alert.recheck_secs).unwrap_or(i64::MAX);
        self.pending.push(Pending {
            deadline: now.saturating_add(recheck),
            requeued: false,
            released: true,
            alert,
        });
    }

    /// The queued downs that would be sent now, for the driver to hold back
    /// the ones muted since they were queued.
    fn due(&self, now: i64) -> Vec<String> {
        self.pending
            .iter()
            .filter(|p| p.deadline <= now && !self.covered_upstream(&p.alert))
            .map(|p| p.alert.id.clone())
            .collect()
    }

    /// Keep a queued down back a little longer: it is muted. A muted down
    /// covers nothing, so what was folded under it is on its own.
    fn hold(&mut self, id: &str, now: i64) {
        if let Some(pending) = self.pending.iter_mut().find(|p| p.alert.id == id) {
            pending.deadline = now.saturating_add(HOLD_SECS);
        }
        if self.covered.remove(id) {
            self.release(now);
        }
    }

    /// Release every expired alert: folded if an upstream alerted meanwhile,
    /// sent otherwise. An expired alert with an upstream *itself still queued*
    /// waits (once) for that upstream's own verdict.
    fn flush(&mut self, now: i64) -> Vec<DownAlert> {
        let mut out = Vec::new();
        loop {
            // Deadline order, so a queued upstream resolves before dependents.
            let expired = self
                .pending
                .iter()
                .enumerate()
                .filter(|(_, p)| p.deadline <= now)
                .min_by_key(|(_, p)| p.deadline)
                .map(|(index, _)| index);
            let Some(index) = expired else { break };
            let mut pending = self.pending.swap_remove(index);

            let upstream_queued = self
                .pending
                .iter()
                .filter(|p| pending.alert.upstreams.contains(&p.alert.id))
                .map(|p| p.deadline)
                .max();
            if self.covered_upstream(&pending.alert) {
                self.fold(pending.alert);
            } else if let Some(upstream_deadline) = upstream_queued
                && !pending.requeued
            {
                pending.requeued = true;
                pending.deadline = upstream_deadline.max(now).saturating_add(1);
                self.pending.push(pending);
            } else {
                self.mark_sent(&pending.alert.id);
                if pending.released {
                    self.settled
                        .extend(pending.alert.incident.map(Settled::Released));
                }
                out.push(pending.alert);
            }
        }
        out
    }

    /// Empty the queue on shutdown: fold what an alerted upstream covers, send
    /// the rest - dropping confirmed downs on the floor is never right. One
    /// waiting for its next check after its cause came back is left folded on
    /// its incident: the next start gives it that check.
    fn drain(&mut self) -> Vec<DownAlert> {
        let pending = std::mem::take(&mut self.pending);
        pending
            .into_iter()
            .filter(|p| !p.released)
            .filter_map(|p| {
                if self.covered_upstream(&p.alert) {
                    self.fold(p.alert);
                    None
                } else {
                    self.suppressed.remove(&p.alert.id);
                    Some(p.alert)
                }
            })
            .collect()
    }

    /// A down alert goes out: it covers its dependents, and its recovery must
    /// be announced - even if an earlier, folded down of the same monitor left
    /// it in `suppressed` (a recovery that never reached us, a restarted task).
    fn mark_sent(&mut self, id: &str) {
        self.covered.insert(id.to_owned());
        self.suppressed.remove(id);
        self.folded.remove(id);
    }

    /// Whether a reminder of `id`'s outage may go out: not while its down
    /// waits in the grouping window, not for a down folded into its root
    /// cause's (the cause's reminder speaks for it), and not for a
    /// local-only down the peers never confirmed.
    fn can_remind(&self, id: &str) -> bool {
        !self.suppressed.contains(id)
            && !self.pending.iter().any(|pending| pending.alert.id == id)
            && self.quiet.get(id).is_none_or(|quiet| quiet.confirmed)
    }

    /// Take up an outage announced (or folded) before a restart. A folded one
    /// is queued as if its cause had just come back: if the cause is still
    /// down it says so meanwhile, and the down folds again.
    fn resume(&mut self, resumed: ResumedDown, now: i64) {
        let ResumedDown {
            alert,
            folded,
            local_only,
        } = resumed;
        if let Some(still_local) = local_only {
            self.quiet.insert(
                alert.id.clone(),
                Quiet {
                    confirmed: !still_local,
                },
            );
            if still_local {
                return;
            }
        }
        self.covered.insert(alert.id.clone());
        if folded {
            self.suppressed.insert(alert.id.clone());
            self.queue_released(alert, now);
        }
    }

    /// The configuration changed. Forget the monitors no longer in it: their
    /// recovery will never come, a queued down of theirs is nobody's business
    /// any more, and a monitor re-added under the same id later must not have
    /// its first real recovery swallowed. The others wait on the upstreams
    /// they have now.
    fn reconfigure(&mut self, config: &Config, now: i64) {
        let known: HashSet<&str> = config.monitors.iter().map(|m| m.id.as_str()).collect();
        self.covered.retain(|id| known.contains(id.as_str()));
        self.suppressed.retain(|id| known.contains(id.as_str()));
        self.quiet.retain(|id, _| known.contains(id.as_str()));
        self.pending.retain(|p| known.contains(p.alert.id.as_str()));
        self.folded.retain(|id, _| known.contains(id.as_str()));
        let waiting = self.pending.iter_mut().map(|p| &mut p.alert);
        for alert in waiting.chain(self.folded.values_mut()) {
            alert.upstreams = topology::transitive_upstreams(&config.monitors, &alert.id)
                .into_iter()
                .map(str::to_owned)
                .collect();
        }
        self.release(now);
    }

    /// Fold a symptom into its (already alerted) cause. The symptom becomes a
    /// cover itself, so a whole dependency chain collapses into one alert.
    fn fold(&mut self, alert: DownAlert) {
        info!(monitor = %alert.id, "down alert folded into its root cause");
        self.settled.extend(alert.incident.map(Settled::Folded));
        self.covered.insert(alert.id.clone());
        self.suppressed.insert(alert.id.clone());
        self.folded.insert(alert.id.clone(), alert);
    }

    fn next_deadline(&self) -> Option<i64> {
        self.pending.iter().map(|p| p.deadline).min()
    }
}

/// Why the driver woke up.
enum Wake {
    /// A message, or `None` once every sender is gone.
    Message(Option<Box<AlertMsg>>),
    Deadline,
    /// The configuration changed (`false`: it never will again).
    Reload(bool),
    Shutdown,
}

/// Spawn the coalescer: receives alerts from every monitor loop, groups them,
/// and hands the notifications to the per-channel delivery [`Lanes`]. The
/// grouping window is read live from the config (`alerts.group_window_secs`;
/// 0 disables grouping entirely).
///
/// It runs until its inbox closes. On shutdown the monitor loops are still
/// finishing their tick, and a down they confirm then must not be lost: the
/// inbox stays open for [`SHUTDOWN_GRACE`], then whatever waits in the
/// grouping window is released and the lanes get a bounded time to deliver.
pub fn spawn(
    mut config: watch::Receiver<Arc<Config>>,
    notifier: Notifiers,
    store: Store,
    mut alerts: mpsc::UnboundedReceiver<AlertMsg>,
    mut shutdown: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut state = Coalescer::default();
        let mut lanes = Lanes::new(notifier, store.clone());
        // Deadlines run on the monotonic clock: a wall clock set back an hour
        // held every queued down for that hour.
        let started = tokio::time::Instant::now();
        let clock = || i64::try_from(started.elapsed().as_secs()).unwrap_or(i64::MAX);
        // Set once shutdown began: when the inbox stops being read.
        let mut closing: Option<tokio::time::Instant> = None;
        // A dropped config sender reads as "changed" forever: once is enough.
        let mut reloads = true;
        loop {
            let now = clock();
            let mut sleep_for = state.next_deadline().map_or(IDLE_SWEEP, |deadline| {
                Duration::from_secs(u64::try_from(deadline - now).unwrap_or(0).max(1))
            });
            if let Some(until) = closing {
                let left = until.saturating_duration_since(tokio::time::Instant::now());
                if left.is_zero() {
                    break;
                }
                sleep_for = sleep_for.min(left);
            }
            let wake = tokio::select! {
                message = alerts.recv() => Wake::Message(message.map(Box::new)),
                () = tokio::time::sleep(sleep_for) => Wake::Deadline,
                changed = config.changed(), if reloads => {
                    reloads = changed.is_ok();
                    Wake::Reload(reloads)
                }
                // A dropped sender reads as "changed" forever: once is enough.
                _ = shutdown.changed(), if closing.is_none() => Wake::Shutdown,
            };
            let now = clock();
            // Before the message, whatever woke us: it may come from a monitor
            // the reload brought in.
            if matches!(wake, Wake::Reload(true)) || config.has_changed().unwrap_or(false) {
                let reloaded = config.borrow_and_update().clone();
                state.reconfigure(&reloaded, now);
            }
            match wake {
                Wake::Message(Some(message)) => {
                    handle(*message, &mut state, &mut lanes, &config, now).await;
                }
                Wake::Message(None) => break,
                Wake::Shutdown => {
                    closing = Some(tokio::time::Instant::now() + SHUTDOWN_GRACE);
                }
                Wake::Deadline | Wake::Reload(_) => {}
            }
            // A silence or a maintenance window that began while a down was
            // queued holds it, like any other: until it ends, or the monitor
            // recovers.
            for id in state.due(now) {
                if muted(&store, &config, &id).await {
                    state.hold(&id, now);
                }
            }
            let due = state.flush(now);
            settle(&store, &mut state).await;
            for alert in due {
                send_down(&mut lanes, &config, alert).await;
            }
        }
        let left = state.drain();
        settle(&store, &mut state).await;
        for alert in left {
            // Still unannounced on its incident: the next start confirms it.
            if !muted(&store, &config, &alert.id).await {
                send_down(&mut lanes, &config, alert).await;
            }
        }
        lanes.close().await;
    })
}

async fn muted(store: &Store, config: &watch::Receiver<Arc<Config>>, id: &str) -> bool {
    let snapshot = config.borrow().clone();
    crate::scheduler::muted_under(store, &snapshot, id).await
}

/// Act on one message of the monitor loops.
async fn handle(
    message: AlertMsg,
    state: &mut Coalescer,
    lanes: &mut Lanes,
    config: &watch::Receiver<Arc<Config>>,
    now: i64,
) {
    match message {
        AlertMsg::Down(alert) => {
            let window = config.borrow().alerts.group_window_secs;
            if let Some(alert) = state.on_down(alert, now, window) {
                send_down(lanes, config, alert).await;
            }
        }
        AlertMsg::Reminder(alert) => {
            if state.can_remind(&alert.id) {
                send_down(lanes, config, alert).await;
            }
        }
        AlertMsg::Ended { id } => state.on_ended(&id, now),
        AlertMsg::Recovered(alert) => {
            let recipients = state.on_recovered(&alert.id, now);
            send_recovered(lanes, config, alert, recipients).await;
        }
        AlertMsg::Resumed(resumed) => state.resume(resumed, now),
        AlertMsg::Degraded(alert) => {
            let (id, routes) = (alert.id.clone(), alert.notify.clone());
            if !lanes.send(&Delivery::Degraded(Arc::new(alert)), routes.as_deref()) {
                stand(&lanes.store, Watch::Degraded, &id).await;
            }
        }
        AlertMsg::Burn(alert) => {
            let (id, routes, watch) = (alert.id.clone(), alert.notify.clone(), alert.watch());
            if !lanes.send(&Delivery::Burn(Arc::new(alert)), routes.as_deref()) {
                stand(&lanes.store, watch, &id).await;
            }
        }
    }
}

/// How long the inbox stays open once shutdown began, for the monitor loops
/// finishing their last tick. The supervisor closes it sooner (it drops the
/// last sender once those loops are done); this bounds the wait when a sender
/// outlives them.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(15);

/// Record what became of the folded downs. Folded, they are not announced by
/// design, so a restart must not take their open incident for an alert that
/// never left; released, they are unannounced until a channel takes them.
async fn settle(store: &Store, state: &mut Coalescer) {
    for settled in std::mem::take(&mut state.settled) {
        let (incident, recorded) = match settled {
            Settled::Folded(id) => (id, db::mark_incident_folded(store, id).await),
            Settled::Released(id) => (id, db::mark_incident_unannounced(store, id).await),
        };
        if let Err(err) = recorded {
            error!("failed to record what became of incident {incident}: {err:#}");
        }
    }
}

async fn mark_notified(store: &Store, incident: i64) {
    if let Err(err) = db::mark_incident_notified(store, incident).await {
        error!("failed to record incident {incident} as announced: {err:#}");
    }
}

/// A degraded or burn-rate alert reached someone (or has nobody to reach):
/// not sent again while its condition lasts.
async fn stand(store: &Store, watch: Watch, monitor_id: &str) {
    alert_once::mark_delivered(store, watch, monitor_id, alert_once::STAGE_WARNING).await;
}

impl BurnAlert {
    fn watch(&self) -> Watch {
        if self.fast {
            Watch::BurnFast
        } else {
            Watch::BurnSlow
        }
    }
}

/// How many notifications one channel may have waiting. A host that falls
/// takes every monitor on it down within seconds, and each is one
/// notification on a channel that may take a second to deliver one: the
/// depth has to hold a whole fleet's downs and recoveries. Beyond it the
/// channel has been stuck for a long while, and the memory spent queueing
/// for it has to stop somewhere (a queued notification is a few hundred
/// bytes).
const LANE_DEPTH: usize = 4096;

/// How long the lanes get to empty on shutdown.
const LANES_CLOSE: Duration = Duration::from_secs(30);

/// One notification queued for a channel.
#[derive(Clone)]
enum Delivery {
    Down(Arc<DownAlert>),
    Recovered(Arc<Recovery>),
    Degraded(Arc<DegradedAlert>),
    Burn(Arc<BurnAlert>),
}

/// A recovery on its way: queued on every channel, each of which looks up on
/// the incident whether it is owed it once its earlier deliveries are done.
struct Recovery {
    alert: RecoveredAlert,
    /// The channels it goes to when the incident cannot say who was told.
    routes: Option<Vec<String>>,
    local_only: bool,
}

impl Delivery {
    /// What makes two waiting notifications the same one: a channel stuck for
    /// an hour must not deliver a down six times when it comes back.
    fn key(&self) -> Option<String> {
        match self {
            Self::Down(alert) => alert
                .incident
                .map(|incident| format!("down:{incident}:{}", alert.local_only)),
            Self::Recovered(recovery) => recovery
                .alert
                .incident
                .map(|incident| format!("recovered:{incident}")),
            Self::Degraded(alert) => Some(format!("degraded:{}", alert.id)),
            Self::Burn(alert) => Some(format!("burn:{}:{}", alert.id, alert.window)),
        }
    }
}

/// The notifications waiting in a lane or being delivered, as (channel,
/// [`Delivery::key`]).
type Waiting = Arc<Mutex<HashSet<(String, String)>>>;

/// One delivery queue per channel, each drained by its own task. A channel
/// that is slow or silent (every attempt running into its timeout) delays only
/// its own notifications: the coalescer never waits on a delivery, and the
/// alerts behind it reach the healthy channels at once. Within a channel the
/// order is kept, so a recovery never overtakes its down.
///
/// A down a full lane did not take is not lost for good: its incident stays
/// unannounced, and the scheduler sends it again (see
/// `scheduler::REANNOUNCE_SECS`).
struct Lanes {
    notifier: Notifiers,
    store: Store,
    senders: HashMap<String, mpsc::Sender<Delivery>>,
    workers: JoinSet<()>,
    waiting: Waiting,
    /// [`LANE_DEPTH`], but for the tests.
    depth: usize,
}

impl Lanes {
    fn new(notifier: Notifiers, store: Store) -> Self {
        Self {
            notifier,
            store,
            senders: HashMap::new(),
            workers: JoinSet::new(),
            waiting: Waiting::default(),
            depth: LANE_DEPTH,
        }
    }

    /// Queue `delivery` on every configured channel `routes` selects (all of
    /// them for `None`), but where the same one is waiting already. Returns
    /// whether there was any: with none, nothing will ever be delivered.
    fn send(&mut self, delivery: &Delivery, routes: Option<&[String]>) -> bool {
        let dispatcher = self.notifier.load_full();
        // A channel removed by a reload: closing its lane ends its task once
        // what it still holds is flushed.
        self.senders
            .retain(|name, _| dispatcher.names().any(|known| known == name));
        let mut targets: Vec<&str> = dispatcher
            .names()
            .filter(|name| routes.is_none_or(|routes| routes.iter().any(|route| route == name)))
            .collect();
        targets.sort_unstable();
        targets.dedup();
        for &name in &targets {
            let sender = if let Some(sender) = self.senders.get(name) {
                sender.clone()
            } else {
                let (sender, inbox) = mpsc::channel(self.depth);
                let lane = Lane {
                    channel: name.to_owned(),
                    notifier: Arc::clone(&self.notifier),
                    store: self.store.clone(),
                    waiting: Arc::clone(&self.waiting),
                    unrecorded: HashSet::new(),
                    missed_degraded: HashSet::new(),
                };
                self.workers.spawn(lane.run(inbox));
                self.senders.insert(name.to_owned(), sender.clone());
                sender
            };
            let key = delivery.key().map(|key| (name.to_owned(), key));
            // Marked before it is queued: the lane may be done with it at once.
            if let Some(key) = &key
                && !lock(&self.waiting).insert(key.clone())
            {
                continue;
            }
            if sender.try_send(delivery.clone()).is_err() {
                error!(channel = %name, depth = self.depth, "notification dropped: the queue of this channel is full");
                if let Some(key) = &key {
                    lock(&self.waiting).remove(key);
                }
            }
        }
        !targets.is_empty()
    }

    /// Stop accepting and let every lane deliver what it holds, for at most
    /// [`LANES_CLOSE`].
    async fn close(mut self) {
        self.senders.clear();
        let emptied = tokio::time::timeout(LANES_CLOSE, async {
            while self.workers.join_next().await.is_some() {}
        });
        if emptied.await.is_err() {
            error!("shutdown: some notifications were still waiting for a slow channel");
        }
    }
}

fn lock(waiting: &Waiting) -> std::sync::MutexGuard<'_, HashSet<(String, String)>> {
    waiting.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One channel's delivery task: its queue, in order, one at a time.
struct Lane {
    channel: String,
    notifier: Notifiers,
    store: Store,
    waiting: Waiting,
    /// Incidents whose down this channel took while the database could not
    /// record it: their recovery is owed all the same.
    unrecorded: HashSet<i64>,
    /// Monitors whose degraded alert this channel did not take.
    missed_degraded: HashSet<String>,
}

impl Lane {
    async fn run(mut self, mut inbox: mpsc::Receiver<Delivery>) {
        while let Some(delivery) = inbox.recv().await {
            let key = delivery.key().map(|key| (self.channel.clone(), key));
            match delivery {
                Delivery::Down(alert) => self.down(&alert).await,
                Delivery::Recovered(recovery) => self.recovered(&recovery).await,
                Delivery::Degraded(alert) => {
                    let event = Event::Degraded {
                        monitor: &alert.name,
                        latency_ms: alert.latency_ms,
                        detail: alert.detail.as_deref(),
                    };
                    if self.deliver(event).await {
                        self.missed_degraded.remove(&alert.id);
                        stand(&self.store, Watch::Degraded, &alert.id).await;
                    } else {
                        self.missed_degraded.insert(alert.id.clone());
                    }
                }
                Delivery::Burn(alert) => {
                    let event = Event::BudgetBurn {
                        monitor: &alert.name,
                        burn_rate_x10: alert.burn_rate_x10,
                        window: alert.window,
                        exhausted_in_secs: alert.exhausted_in_secs,
                    };
                    if self.deliver(event).await {
                        stand(&self.store, alert.watch(), &alert.id).await;
                    }
                }
            }
            if let Some(key) = &key {
                lock(&self.waiting).remove(key);
            }
        }
    }

    /// Whether this channel, still configured, accepted the event.
    async fn deliver(&self, event: Event<'_>) -> bool {
        let dispatcher: Arc<Dispatcher> = self.notifier.load_full();
        let configured = dispatcher.names().any(|name| name == self.channel);
        let only = std::slice::from_ref(&self.channel);
        dispatcher.dispatch(event, Some(only)).await.is_empty() && configured
    }

    async fn down(&mut self, alert: &DownAlert) {
        let impacted: Vec<&str> = alert.impacted.iter().map(String::as_str).collect();
        let event = Event::Down {
            monitor: &alert.name,
            error: alert.error.as_deref(),
            cause: alert.cause_name.as_deref(),
            impacted: &impacted,
            vantage: alert.vantage.as_deref(),
            event: alert.event.as_deref(),
            local_only: alert.local_only,
            down_for_secs: alert.down_for_secs,
        };
        // Announced as soon as one channel took it: from here on a restart
        // resumes the outage instead of alerting again.
        if self.deliver(event).await
            && let Some(incident) = alert.incident
            && let Err(err) = db::mark_incident_taken(&self.store, incident, &self.channel).await
        {
            error!("failed to record incident {incident} as announced: {err:#}");
            self.unrecorded.insert(incident);
        }
    }

    async fn recovered(&mut self, recovery: &Recovery) {
        let alert = &recovery.alert;
        let routed = recovery
            .routes
            .as_ref()
            .is_none_or(|routes| routes.contains(&self.channel));
        let owed = match alert.incident {
            Some(incident) => match db::recovery_owed(&self.store, incident).await {
                Ok(Some(owed)) => owed.contains(&self.channel) || self.unrecorded.remove(&incident),
                Ok(None) => routed,
                Err(err) => {
                    error!("failed to read who was told of incident {incident}: {err:#}");
                    routed
                }
            },
            None => routed,
        };
        let told_degraded = alert.degraded && routed && !self.missed_degraded.remove(&alert.id);
        if owed || told_degraded {
            // As recorded: a recovery sent again, or after a restart, has
            // only the incident to know it by.
            let local_only = match alert.incident {
                Some(incident) => db::incident_local_only(&self.store, incident)
                    .await
                    .map_or(recovery.local_only, |recorded| recorded == Some(true)),
                None => recovery.local_only,
            };
            let event = Event::Recovered {
                monitor: &alert.name,
                local_only,
            };
            if self.deliver(event).await
                && let Some(incident) = alert.incident
                && let Err(err) =
                    db::mark_recovery_taken(&self.store, incident, &self.channel).await
            {
                error!("failed to record the recovery of incident {incident}: {err:#}");
            }
        } else if routed {
            info!(channel = %self.channel, monitor = %alert.name, "recovery not sent: this channel is not owed it");
        }
        if alert.degraded {
            // Here and not where it is queued: a degraded alert still waiting
            // in this lane would have set the mark again after it was cleared.
            alert_once::rearm(&self.store, Watch::Degraded, &alert.id).await;
        }
    }
}

/// Where local-only alerts go, as `alerts.notify_unconfirmed` says.
#[derive(Debug, Clone, PartialEq, Eq)]
enum LocalOnlyRoute {
    /// The key is not set: the monitor's own channels. The default errs on
    /// the side of telling someone - "a peer answered up" must not be enough
    /// to silence a down.
    Monitor,
    /// The quiet channels the operator named.
    Quiet(Vec<String>),
    /// An explicitly empty list: recorded, never sent.
    RecordOnly,
}

/// The local-only routing, read live.
fn local_only_route(config: &watch::Receiver<Arc<Config>>) -> LocalOnlyRoute {
    match &config.borrow().alerts.notify_unconfirmed {
        None => LocalOnlyRoute::Monitor,
        Some(quiet) if quiet.is_empty() => LocalOnlyRoute::RecordOnly,
        Some(quiet) => LocalOnlyRoute::Quiet(quiet.clone()),
    }
}

/// Queue a down for its channels. One that has nowhere to go by design
/// (local-only and record-only, or no channel at all) is settled on its
/// incident right away.
async fn send_down(lanes: &mut Lanes, config: &watch::Receiver<Arc<Config>>, mut alert: DownAlert) {
    let incident = alert.incident;
    if alert.again
        && let Some(incident) = incident
        && db::incident_notified(&lanes.store, incident)
            .await
            .is_ok_and(|notified| notified)
    {
        info!(monitor = %alert.id, "down not sent again: a channel has taken it since");
        return;
    }
    if alert.impacted.is_empty() && alert.cause_name.is_none() {
        // Folded when it was confirmed, a down that outlived its cause is the
        // root of what is behind it now.
        let config = config.borrow();
        alert.impacted = topology::transitive_dependents(&config.monitors, &alert.id)
            .into_iter()
            .filter_map(|id| topology::monitor_name(&config.monitors, id))
            .map(str::to_owned)
            .collect();
    }
    let routes = if alert.local_only {
        match local_only_route(config) {
            LocalOnlyRoute::Monitor => {
                info!(monitor = %alert.id, "down seen from this node only: sent to the monitor's channels, flagged");
                alert.notify.clone()
            }
            LocalOnlyRoute::Quiet(quiet) => {
                info!(monitor = %alert.id, "down seen from this node only: sent to notify_unconfirmed");
                Some(quiet)
            }
            LocalOnlyRoute::RecordOnly => {
                info!(monitor = %alert.id, "down seen from this node only: recorded, not sent");
                if let Some(incident) = incident {
                    mark_notified(&lanes.store, incident).await;
                }
                return;
            }
        }
    } else {
        alert.notify.clone()
    };
    let queued = lanes.send(&Delivery::Down(Arc::new(alert)), routes.as_deref());
    if let Some(incident) = incident
        && !queued
    {
        mark_notified(&lanes.store, incident).await;
    }
}

/// Announce a recovery to whoever received the down (see [`Recipients`]).
/// The incident knows who that was; the routes are for when it does not (no
/// incident could be recorded, or it dates from before that was kept).
async fn send_recovered(
    lanes: &mut Lanes,
    config: &watch::Receiver<Arc<Config>>,
    alert: RecoveredAlert,
    recipients: Recipients,
) {
    // Nobody, as far as this process remembers. With an incident the lanes
    // still ask it: a down sent twice may be on its way to one of them.
    let nobody = recipients == Recipients::Nobody && !alert.degraded;
    if nobody && alert.incident.is_none() {
        return;
    }
    let notify = alert.notify.clone();
    let quiet_too = |quiet: Vec<String>| {
        // `None` is every channel, which includes the quiet ones.
        notify.clone().map(|mut routes| {
            for route in quiet {
                if !routes.contains(&route) {
                    routes.push(route);
                }
            }
            routes
        })
    };
    let routes = match (recipients, local_only_route(config)) {
        _ if nobody => Some(Vec::new()),
        (Recipients::Quiet, LocalOnlyRoute::RecordOnly) if !alert.degraded => Some(Vec::new()),
        (Recipients::Quiet, LocalOnlyRoute::Quiet(quiet)) if !alert.degraded => Some(quiet),
        (Recipients::Quiet | Recipients::Both, LocalOnlyRoute::Quiet(quiet)) => quiet_too(quiet),
        // The local-only down went to the monitor's own channels, so that is
        // where "whoever received it" is, confirmed later or not.
        _ => notify,
    };
    let (id, degraded) = (alert.id.clone(), alert.degraded);
    // Every lane looks for itself on the incident; without one, the routes
    // are all there is.
    let targets = if alert.incident.is_some() {
        None
    } else {
        routes.clone()
    };
    let queued = lanes.send(
        &Delivery::Recovered(Arc::new(Recovery {
            local_only: recipients == Recipients::Quiet,
            routes,
            alert,
        })),
        targets.as_deref(),
    );
    if degraded && !queued {
        alert_once::rearm(&lanes.store, Watch::Degraded, &id).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn down(id: &str, upstreams: &[&str]) -> DownAlert {
        DownAlert {
            id: id.to_owned(),
            name: id.to_uppercase(),
            error: None,
            upstreams: upstreams.iter().map(|&u| u.to_owned()).collect(),
            cause_name: upstreams.first().map(|u| u.to_uppercase()),
            impacted: Vec::new(),
            notify: None,
            vantage: None,
            event: None,
            local_only: false,
            incident: None,
            down_for_secs: None,
            again: false,
            recheck_secs: 60,
        }
    }

    /// A recovery with nothing but its monitor known.
    fn up(id: &str, name: &str, notify: Option<Vec<String>>) -> AlertMsg {
        AlertMsg::Recovered(RecoveredAlert {
            id: id.to_owned(),
            name: name.to_owned(),
            notify,
            incident: None,
            degraded: false,
        })
    }

    fn resumed(alert: DownAlert, folded: bool, local_only: Option<bool>) -> ResumedDown {
        ResumedDown {
            alert,
            folded,
            local_only,
        }
    }

    fn local(id: &str, upstreams: &[&str]) -> DownAlert {
        DownAlert {
            local_only: true,
            ..down(id, upstreams)
        }
    }

    #[test]
    fn a_local_only_down_skips_grouping_and_covers_nothing() {
        let mut c = Coalescer::default();
        // Out at once (to the quiet channels), even with an upstream.
        assert!(c.on_down(local("db", &[]), 100, 30).is_some());
        assert!(c.on_down(local("api", &["db"]), 100, 30).is_some());
        // A dependent's real down is not folded into a local-only one.
        assert!(c.on_down(down("web", &["db"]), 110, 30).is_none());
        assert_eq!(c.flush(141).len(), 1);
        // Recoveries go back to whoever received the down.
        assert_eq!(c.on_recovered("db", 200), Recipients::Quiet);
        assert_eq!(c.on_recovered("web", 200), Recipients::Usual);
    }

    #[test]
    fn reminders_go_only_where_the_down_went() {
        let mut c = Coalescer::default();
        assert!(c.on_down(down("db", &[]), 0, 30).is_some());
        assert!(c.can_remind("db"));
        // Still waiting in the window, then folded into its cause.
        assert!(c.on_down(down("web", &["db"]), 0, 30).is_none());
        assert!(!c.can_remind("web"));
        assert!(c.flush(31).is_empty());
        assert!(!c.can_remind("web"));
        // A local-only down, until the peers confirm it.
        assert!(c.on_down(local("api", &[]), 0, 30).is_some());
        assert!(!c.can_remind("api"));
        c.resume(resumed(down("api", &[]), false, Some(false)), 0);
        assert!(c.can_remind("api"));
    }

    #[test]
    fn a_local_only_down_confirmed_later_recovers_everywhere() {
        let mut c = Coalescer::default();
        assert!(c.on_down(local("db", &[]), 100, 30).is_some());
        // Re-asked, the peers now see it down too: the real alert goes out.
        assert!(c.on_down(down("db", &[]), 400, 30).is_some());
        assert_eq!(c.on_recovered("db", 500), Recipients::Both);
        // The next incident starts clean.
        assert!(c.on_down(down("db", &[]), 600, 30).is_some());
        assert_eq!(c.on_recovered("db", 700), Recipients::Usual);
    }

    #[test]
    fn roots_send_immediately_and_cover_their_dependents() {
        let mut c = Coalescer::default();
        // Root: out immediately.
        assert!(c.on_down(down("db", &[]), 100, 30).is_some());
        // Dependent of a covered upstream: folded on arrival.
        assert!(c.on_down(down("api", &["db"]), 110, 30).is_none());
        assert!(c.flush(1000).is_empty());
        // The folded dependent's recovery is silent; the root's is not.
        assert_eq!(Recipients::Nobody, c.on_recovered("api", 120));
        assert_eq!(Recipients::Usual, c.on_recovered("db", 130));
    }

    #[test]
    fn dependent_waits_then_sends_when_no_upstream_alerts() {
        let mut c = Coalescer::default();
        assert!(c.on_down(down("api", &["db"]), 100, 30).is_none());
        assert!(c.flush(120).is_empty()); // window still open
        let sent = c.flush(131);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].id, "api");
        // Its recovery is announced normally.
        assert_eq!(Recipients::Usual, c.on_recovered("api", 200));
    }

    #[test]
    fn dependent_folds_when_upstream_alerts_within_window() {
        let mut c = Coalescer::default();
        // The dependent confirms FIRST - the realistic cascade race, where db
        // does not even have enough recorded failures yet to be derived down.
        assert!(c.on_down(down("api", &["db"]), 100, 30).is_none());
        assert!(c.on_down(down("db", &[]), 110, 30).is_some());
        assert!(c.flush(131).is_empty(), "api folded into db");
        assert_eq!(Recipients::Nobody, c.on_recovered("api", 200));
    }

    #[test]
    fn cascades_collapse_into_one_alert() {
        let mut c = Coalescer::default();
        // db -> api -> web chain: only db's alert goes out.
        assert!(c.on_down(down("db", &[]), 100, 30).is_some());
        assert!(c.on_down(down("api", &["db"]), 105, 30).is_none());
        assert!(c.on_down(down("web", &["api", "db"]), 140, 30).is_none());
        assert!(c.flush(200).is_empty());
    }

    #[test]
    fn flap_within_window_sends_nothing() {
        let mut c = Coalescer::default();
        assert!(c.on_down(down("api", &["db"]), 100, 30).is_none());
        // Recovered before the window closed: drop the down AND the recovery.
        assert_eq!(Recipients::Nobody, c.on_recovered("api", 110));
        assert!(c.flush(131).is_empty());
    }

    #[test]
    fn dependent_waits_for_a_queued_upstream() {
        let mut c = Coalescer::default();
        // web (upstream api) expires before api (upstream db) does.
        assert!(c.on_down(down("web", &["api", "db"]), 100, 10).is_none());
        assert!(c.on_down(down("api", &["db"]), 105, 10).is_none());
        // At 111 web expires but api is still queued: web waits once more.
        assert!(c.flush(111).is_empty());
        // At 116 api expires (db never alerted): api sends, then web folds.
        let sent = c.flush(116);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].id, "api");
        assert!(c.flush(200).is_empty());
        assert_eq!(Recipients::Nobody, c.on_recovered("web", 300));
    }

    /// The dependent is still down once its cause is back: nobody was told
    /// about it, so it is announced - after one more check of its own - and
    /// its recovery with it. What it takes down stays folded, under it now.
    #[test]
    fn a_dependent_that_outlives_its_cause_is_announced() {
        let mut c = Coalescer::default();
        assert!(c.on_down(down("db", &[]), 0, 30).is_some());
        let api = DownAlert {
            incident: Some(7),
            ..down("api", &["db"])
        };
        assert!(c.on_down(api, 0, 30).is_none());
        assert!(c.on_down(down("web", &["api", "db"]), 0, 30).is_none());
        assert_eq!(std::mem::take(&mut c.settled), [Settled::Folded(7)]);

        assert_eq!(c.on_recovered("db", 1000), Recipients::Usual);
        assert!(c.flush(1059).is_empty(), "one more check first");
        assert!(!c.can_remind("api"));
        let sent = c.flush(1060);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].id, "api");
        assert_eq!(sent[0].cause_name, None, "its cause is back");
        assert_eq!(c.settled, [Settled::Released(7)]);
        assert!(c.can_remind("api"));
        assert_eq!(c.on_recovered("web", 1100), Recipients::Nobody);
        assert_eq!(c.on_recovered("api", 1100), Recipients::Usual);
    }

    /// The usual end of a cascade: the dependents come back at their own next
    /// check, a little after their cause. Nothing is said.
    #[test]
    fn a_dependent_back_soon_after_its_cause_stays_silent() {
        let mut c = Coalescer::default();
        assert!(c.on_down(down("db", &[]), 0, 30).is_some());
        assert!(c.on_down(down("api", &["db"]), 0, 30).is_none());
        c.on_recovered("db", 100);
        assert_eq!(c.on_recovered("api", 150), Recipients::Nobody);
        assert!(c.flush(1000).is_empty());

        // The cause falls again before the dependent's check: folded again.
        assert!(c.on_down(down("db", &[]), 0, 30).is_some());
        assert!(c.on_down(down("api", &["db"]), 0, 30).is_none());
        c.on_recovered("db", 100);
        assert!(c.on_down(down("db", &[]), 120, 30).is_some());
        assert!(c.flush(1000).is_empty());
        assert_eq!(c.on_recovered("api", 1010), Recipients::Nobody);
    }

    #[test]
    fn a_dependent_stays_folded_while_another_cause_lasts() {
        let mut c = Coalescer::default();
        assert!(c.on_down(down("db", &[]), 0, 30).is_some());
        assert!(c.on_down(down("cdn", &[]), 0, 30).is_some());
        assert!(c.on_down(down("web", &["db", "cdn"]), 0, 30).is_none());
        c.on_recovered("db", 100);
        assert_eq!(c.next_deadline(), None);
        c.on_recovered("cdn", 200);
        assert_eq!(c.next_deadline(), Some(260));
    }

    /// Muted or only degraded, a cause that is up again explains nothing any
    /// more, and a queued down that is over is not sent; the recovery comes
    /// later, to whoever was told.
    #[test]
    fn an_outage_that_ended_without_a_recovery_yet_releases_its_dependents() {
        let mut c = Coalescer::default();
        assert!(c.on_down(down("db", &[]), 0, 30).is_some());
        assert!(c.on_down(down("api", &["db"]), 0, 30).is_none());
        c.on_ended("db", 100);
        assert_eq!(c.flush(160).len(), 1);
        assert_eq!(c.on_recovered("db", 500), Recipients::Usual);

        assert!(c.on_down(down("web", &["cdn"]), 600, 30).is_none());
        c.on_ended("web", 610);
        assert!(c.flush(700).is_empty());
        assert_eq!(c.on_recovered("web", 800), Recipients::Nobody);
    }

    /// Sent again while the first still waits in a long window: one place in
    /// the queue, one alert, at the first one's deadline.
    #[test]
    fn a_down_queued_twice_is_sent_once() {
        let mut c = Coalescer::default();
        assert!(c.on_down(down("api", &["db"]), 0, 1200).is_none());
        let again = DownAlert {
            again: true,
            ..down("api", &["db"])
        };
        assert!(c.on_down(again, 600, 1200).is_none());
        assert_eq!(c.next_deadline(), Some(1200));
        assert_eq!(c.flush(1200).len(), 1);
        assert_eq!(c.flush(9000).len(), 0);
    }

    #[test]
    fn a_muted_down_is_held_and_covers_nothing() {
        let mut c = Coalescer::default();
        assert!(c.on_down(down("api", &["db"]), 0, 30).is_none());
        assert_eq!(c.due(29), Vec::<String>::new());
        assert_eq!(c.due(30), ["api"]);
        c.hold("api", 30);
        assert!(c.flush(30).is_empty());
        // Over while muted: never sent.
        let mut over = Coalescer::default();
        assert!(over.on_down(down("api", &["db"]), 0, 30).is_none());
        over.hold("api", 30);
        over.on_ended("api", 40);
        assert!(over.flush(1000).is_empty());
        // Still down when the mute ends: sent.
        assert_eq!(c.flush(30 + HOLD_SECS).len(), 1);

        // Released from its cause but muted: what is behind it is on its own.
        let mut c = Coalescer::default();
        assert!(c.on_down(down("db", &[]), 0, 30).is_some());
        assert!(c.on_down(down("api", &["db"]), 0, 30).is_none());
        assert!(c.on_down(down("web", &["api", "db"]), 0, 30).is_none());
        c.on_recovered("db", 100);
        assert_eq!(c.due(160), ["api"]);
        c.hold("api", 160);
        // As the driver does it: every wake, the muted one is held again.
        let mut sent = Vec::new();
        for now in 160..400 {
            if c.due(now).iter().any(|id| id == "api") {
                c.hold("api", now);
            }
            sent.extend(c.flush(now).into_iter().map(|alert| alert.id));
        }
        assert_eq!(sent, ["web"]);
    }

    /// After a restart: what was announced covers again, what was folded is
    /// silent with its cause down, and announced without it.
    #[test]
    fn a_restart_takes_up_the_cause_and_what_it_folded() {
        let mut c = Coalescer::default();
        c.resume(resumed(down("api", &["db"]), true, None), 0);
        c.resume(resumed(down("db", &[]), false, None), 1);
        assert!(!c.can_remind("api"));
        assert!(c.flush(60).is_empty(), "folded again");
        assert_eq!(c.on_recovered("api", 100), Recipients::Nobody);
        assert_eq!(c.on_recovered("db", 100), Recipients::Usual);

        let mut c = Coalescer::default();
        c.resume(resumed(down("api", &["db"]), true, None), 0);
        assert_eq!(c.flush(60).len(), 1, "its cause is back");
        assert_eq!(c.on_recovered("api", 100), Recipients::Usual);

        // A local-only down covers nothing, before a restart as after.
        let mut c = Coalescer::default();
        c.resume(resumed(down("db", &[]), false, Some(true)), 0);
        assert!(c.on_down(down("api", &["db"]), 0, 30).is_none());
        assert_eq!(c.flush(30).len(), 1);
    }

    /// Stopped while a dependent waits for its next check: not announced on
    /// the way out, the next start takes it up as folded.
    #[test]
    fn a_shutdown_does_not_announce_a_dependent_awaiting_its_check() {
        let mut c = Coalescer::default();
        assert!(c.on_down(down("db", &[]), 0, 30).is_some());
        assert!(c.on_down(down("api", &["db"]), 0, 30).is_none());
        c.on_recovered("db", 100);
        c.settled.clear();
        assert!(c.drain().is_empty());
        assert_eq!(c.settled, []);
    }

    #[test]
    fn a_sent_down_clears_a_stale_suppression() {
        let mut c = Coalescer::default();
        // api was over before its window ended...
        assert!(c.on_down(down("api", &["db"]), 100, 30).is_none());
        c.on_ended("api", 105);
        // ...and its recovery never arrives (the old task was replaced).
        // Much later api goes down on its own and the alert is sent: its
        // recovery must be announced, not swallowed by the stale entry.
        assert!(c.on_down(down("api", &["db"]), 1000, 30).is_none());
        assert_eq!(c.flush(1030).len(), 1);
        assert_eq!(Recipients::Usual, c.on_recovered("api", 1100));
    }

    /// The configuration changes under the coalescer: a removed monitor is
    /// forgotten, queued down included; one whose cause is removed, or is no
    /// longer its cause, is on its own.
    #[test]
    fn a_reload_forgets_removed_monitors_and_frees_their_dependents() {
        let config = |monitors: &[(&str, &str)]| {
            let mut toml = "[page]\n[server]\n".to_owned();
            for (id, upstreams) in monitors {
                use std::fmt::Write as _;
                let _ = write!(
                    toml,
                    "[[monitors]]\nid = \"{id}\"\nname = \"{id}\"\n\
                     target = \"https://example.com\"\ninterval_secs = 60\n\
                     depends_on = [{upstreams}]\n"
                );
            }
            crate::config::parse(&toml).unwrap()
        };
        let folded = || {
            let mut c = Coalescer::default();
            assert!(c.on_down(down("db", &[]), 0, 30).is_some());
            assert!(c.on_down(down("api", &["db"]), 0, 30).is_none());
            assert!(c.on_down(down("gone", &["cdn"]), 0, 30).is_none());
            c
        };
        let mut c = folded();
        c.reconfigure(&config(&[("db", ""), ("api", "\"db\"")]), 10);
        assert!(c.flush(1000).is_empty(), "gone is queued no more");
        assert!(c.suppressed.contains("api"));

        let mut c = folded();
        c.reconfigure(&config(&[("db", "")]), 10);
        assert!(c.suppressed.is_empty() && c.folded.is_empty());

        for (reloaded, why) in [
            (config(&[("api", "")]), "its cause is removed"),
            (config(&[("db", ""), ("api", "")]), "no longer depends"),
        ] {
            let mut c = folded();
            c.reconfigure(&reloaded, 10);
            assert_eq!(c.flush(70).len(), 1, "{why}");
        }
    }

    #[test]
    fn window_zero_disables_grouping() {
        let mut c = Coalescer::default();
        assert!(c.on_down(down("api", &["db"]), 100, 0).is_some());
    }

    /// However late a dependent confirms (a long interval, a high
    /// threshold), its cause explains it for as long as it lasts.
    #[test]
    fn a_cause_is_remembered_for_as_long_as_it_is_down() {
        let mut c = Coalescer::default();
        assert!(c.on_down(down("db", &[]), 100, 30).is_some());
        assert!(c.on_down(down("api", &["db"]), 90_000, 30).is_none());
        assert_eq!(c.next_deadline(), None, "folded, not queued");
        // Once it is back it explains nothing: a new symptom waits its own
        // window and is sent.
        c.on_recovered("api", 90_010);
        c.on_recovered("db", 90_010);
        assert!(c.on_down(down("web", &["db"]), 90_020, 30).is_none());
        assert_eq!(c.next_deadline(), Some(90_050));
        assert_eq!(c.flush(90_050).len(), 1);
        assert_eq!(c.next_deadline(), None);
    }

    #[test]
    fn the_next_deadline_is_the_earliest_queued() {
        let mut c = Coalescer::default();
        assert_eq!(c.next_deadline(), None);
        assert!(c.on_down(down("api", &["db"]), 200, 30).is_none());
        assert!(c.on_down(down("web", &["cdn"]), 150, 30).is_none());
        assert_eq!(c.next_deadline(), Some(180));
    }

    /// Shutdown sends what is still queued, and folds - with its incident
    /// settled - what an upstream already announced covers.
    #[test]
    fn a_drain_sends_what_waits_and_folds_what_is_covered() {
        let mut c = Coalescer::default();
        assert!(c.on_down(down("web", &["cdn"]), 100, 30).is_none());
        let waiting = DownAlert {
            incident: Some(7),
            down_for_secs: None,
            ..down("api", &["db"])
        };
        assert!(c.on_down(waiting, 100, 30).is_none());
        // The upstream of one of them alerts before the window ends.
        assert!(c.on_down(down("db", &[]), 105, 30).is_some());
        let sent = c.drain();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].id, "web");
        assert_eq!(
            c.settled,
            [Settled::Folded(7)],
            "the folded down's incident is not settled"
        );
        assert_eq!(c.next_deadline(), None);
        // The one sent owes its recovery; the folded one does not.
        assert_eq!(c.on_recovered("web", 200), Recipients::Usual);
        assert_eq!(c.on_recovered("api", 200), Recipients::Nobody);
    }

    /// A coalescer over two real channels, `main` (the monitor's own) and
    /// `quiet`, for the local-only routing tests.
    struct Routed {
        main: crate::testing::Posts,
        quiet: crate::testing::Posts,
        tx: mpsc::UnboundedSender<AlertMsg>,
        config_tx: watch::Sender<Arc<Config>>,
        shutdown_tx: watch::Sender<bool>,
        task: JoinHandle<()>,
        toml: Box<dyn Fn(&str) -> String>,
    }

    impl Routed {
        /// `unconfirmed`: the `[alerts]` line setting `notify_unconfirmed`,
        /// or nothing.
        async fn new(unconfirmed: &str) -> Self {
            let (main_url, main) = crate::testing::webhook_sink().await;
            let (quiet_url, quiet) = crate::testing::webhook_sink().await;
            let toml = Box::new(move |unconfirmed: &str| {
                format!(
                    r#"
                    [page]
                    [server]
                    [alerts]
                    group_window_secs = 0
                    {unconfirmed}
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
                )
            });
            let config = Arc::new(crate::config::parse(&toml(unconfirmed)).unwrap());
            let client = crate::http::client(None).unwrap();
            let notifier = crate::notifications::shared(&config, &client);
            let (config_tx, config_rx) = watch::channel(Arc::clone(&config));
            let (tx, rx) = mpsc::unbounded_channel();
            let (shutdown_tx, shutdown_rx) = watch::channel(false);
            let task = spawn(
                config_rx,
                notifier,
                Store::in_memory().await,
                rx,
                shutdown_rx,
            );
            Self {
                main,
                quiet,
                tx,
                config_tx,
                shutdown_tx,
                task,
                toml,
            }
        }

        fn reload(&self, unconfirmed: &str) {
            self.config_tx
                .send(Arc::new(
                    crate::config::parse(&(self.toml)(unconfirmed)).unwrap(),
                ))
                .unwrap();
        }

        fn down(&self, local_only: bool) {
            self.tx
                .send(AlertMsg::Down(DownAlert {
                    name: "API".to_owned(),
                    notify: Some(vec!["main".to_owned()]),
                    local_only,
                    ..down("api", &[])
                }))
                .unwrap();
        }

        fn recovered(&self) {
            self.tx
                .send(up("api", "API", Some(vec!["main".to_owned()])))
                .unwrap();
        }

        /// Wait until the coalescer has dispatched everything sent so far.
        async fn settle(&self) {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }

        /// Shutdown, then the inbox closing, ends it at once.
        async fn close(self) {
            self.shutdown_tx.send(true).unwrap();
            drop(self.tx);
            self.task.await.unwrap();
        }
    }

    /// The whole route, through real channels: with quiet channels named, a
    /// local-only down reaches them only (flagged in the webhook), its
    /// confirmation by the peers reaches the usual one, and each recovery
    /// goes to whoever got a down.
    #[tokio::test]
    async fn local_only_downs_page_the_quiet_channel_only() {
        let routed = Routed::new(r#"notify_unconfirmed = ["quiet"]"#).await;
        let (main, quiet) = (&routed.main, &routed.quiet);

        // Seen up by the peers: the quiet channel only, flagged.
        routed.down(true);
        routed.settle().await;
        assert_eq!(crate::testing::events(main), Vec::<String>::new());
        assert_eq!(crate::testing::events(quiet), ["down"]);
        assert_eq!(quiet.lock().unwrap()[0]["local_only"], true);
        // Its recovery: the quiet channel only, flagged too.
        routed.recovered();
        routed.settle().await;
        assert_eq!(crate::testing::events(main), Vec::<String>::new());
        assert_eq!(crate::testing::events(quiet), ["down", "recovered"]);
        assert_eq!(quiet.lock().unwrap()[1]["local_only"], true);

        // Local-only, then confirmed when the peers are asked again: one
        // real down on the usual channel; the recovery reaches both.
        routed.down(true);
        routed.down(false);
        routed.recovered();
        routed.settle().await;
        assert_eq!(crate::testing::events(main), ["down", "recovered"]);
        assert_eq!(main.lock().unwrap()[0]["local_only"], false);
        assert_eq!(
            crate::testing::events(quiet),
            ["down", "recovered", "down", "recovered"]
        );

        // An explicitly empty notify_unconfirmed: only recorded.
        routed.reload("notify_unconfirmed = []");
        routed.down(true);
        routed.recovered();
        routed.settle().await;
        assert_eq!(crate::testing::events(main).len(), 2);
        assert_eq!(crate::testing::events(quiet).len(), 4);
        routed.close().await;
    }

    /// Without `notify_unconfirmed` a local-only down is never silent: a
    /// peer's "up" alone must not hide it. It reaches the monitor's own
    /// channels, flagged, and so does its recovery.
    #[tokio::test]
    async fn local_only_downs_default_to_the_monitors_own_channels() {
        let routed = Routed::new("").await;
        let (main, quiet) = (&routed.main, &routed.quiet);

        routed.down(true);
        routed.recovered();
        routed.settle().await;
        assert_eq!(crate::testing::events(main), ["down", "recovered"]);
        assert_eq!(main.lock().unwrap()[0]["local_only"], true);
        assert_eq!(main.lock().unwrap()[1]["local_only"], true);

        // Confirmed later: the real down follows on the same channels, and
        // the recovery is no longer a local-only one.
        routed.down(true);
        routed.down(false);
        routed.recovered();
        routed.settle().await;
        let sent = main.lock().unwrap().clone();
        assert_eq!(sent.len(), 5);
        assert_eq!(sent[2]["local_only"], true);
        assert_eq!(sent[3]["local_only"], false);
        assert_eq!(sent[4]["local_only"], false);

        // The quiet channel is only one more channel until it is named.
        assert_eq!(crate::testing::events(quiet), Vec::<String>::new());
        routed.close().await;
    }

    /// A channel that accepts the connection and never answers holds only its
    /// own lane: the other channel gets every alert at once, in order, and
    /// the incident is marked announced as soon as that one took the down.
    #[tokio::test]
    async fn a_silent_channel_delays_only_its_own_lane() {
        let (healthy_url, healthy) = crate::testing::webhook_sink().await;
        // Accepts, reads nothing, answers nothing.
        let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let silent_url = format!("http://{}/hook", silent.local_addr().unwrap());
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((socket, _)) = silent.accept().await {
                held.push(socket);
            }
        });
        let config = Arc::new(
            crate::config::parse(&format!(
                r#"
                [page]
                [server]
                [[channels]]
                name = "healthy"
                type = "webhook"
                url = "{healthy_url}"
                [[channels]]
                name = "silent"
                type = "webhook"
                url = "{silent_url}"
                [[monitors]]
                id = "api"
                name = "API"
                target = "https://example.com"
                interval_secs = 60
                "#
            ))
            .unwrap(),
        );
        let store = Store::in_memory().await;
        let incident = db::insert_incident_start(&store, "api", None, None, None, &[], None, None)
            .await
            .unwrap();
        let client = crate::http::client(None).unwrap();
        let notifier = crate::notifications::shared(&config, &client);
        let (_config_tx, config_rx) = watch::channel(Arc::clone(&config));
        let (tx, rx) = mpsc::unbounded_channel();
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        let task = spawn(config_rx, notifier, store.clone(), rx, shutdown_rx);

        tx.send(AlertMsg::Down(DownAlert {
            incident: Some(incident),
            down_for_secs: None,
            ..down("api", &[])
        }))
        .unwrap();
        tx.send(up("api", "API", None)).unwrap();
        tx.send(AlertMsg::Down(down("api", &[]))).unwrap();

        // Well inside the silent channel's first timeout (15s per attempt).
        let started = std::time::Instant::now();
        while crate::testing::events(&healthy).len() < 3 {
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "the healthy channel waited on the silent one"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            crate::testing::events(&healthy),
            ["down", "recovered", "down"]
        );
        for _ in 0..100 {
            if db::incident_notified(&store, incident).await.unwrap() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(db::incident_notified(&store, incident).await.unwrap());
        // The silent lane is still on its first delivery: don't wait for it.
        task.abort();
    }

    /// A configuration with one webhook channel per `(name, url)`.
    fn channels(urls: &[(&str, &str)]) -> Arc<Config> {
        let mut toml = "[page]\n[server]\n[alerts]\ngroup_window_secs = 0\n".to_owned();
        for (name, url) in urls {
            use std::fmt::Write as _;
            let _ = write!(
                toml,
                "[[channels]]\nname = \"{name}\"\ntype = \"webhook\"\nurl = \"{url}\"\n"
            );
        }
        Arc::new(crate::config::parse(&toml).unwrap())
    }

    fn lanes(config: &Config, store: &Store) -> Lanes {
        let client = crate::http::client(None).unwrap();
        Lanes::new(crate::notifications::shared(config, &client), store.clone())
    }

    /// The recovery of `incident`, as the driver queues it.
    fn recovery(incident: i64) -> Delivery {
        Delivery::Recovered(Arc::new(Recovery {
            alert: RecoveredAlert {
                id: "api".to_owned(),
                name: "API".to_owned(),
                notify: None,
                incident: Some(incident),
                degraded: false,
            },
            routes: None,
            local_only: false,
        }))
    }

    /// Until every lane is done with what it holds.
    async fn idle(lanes: &Lanes) {
        let started = std::time::Instant::now();
        while !lock(&lanes.waiting).is_empty() {
            assert!(started.elapsed() < Duration::from_secs(10), "never done");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// A channel whose down failed does not get the recovery; one whose
    /// recovery failed stays owed it, until it takes it, once.
    #[tokio::test]
    async fn a_recovery_goes_to_the_channels_that_took_the_down() {
        let (good_url, good) = crate::testing::webhook_sink().await;
        let (bad_url, bad, accepting) = crate::testing::webhook_switch().await;
        let store = Store::in_memory().await;
        let mut lanes = lanes(&channels(&[("good", &good_url), ("bad", &bad_url)]), &store);
        let id = incident(&store, "api").await;
        let alert = |local_only| {
            Delivery::Down(Arc::new(DownAlert {
                incident: Some(id),
                local_only,
                ..down("api", &[])
            }))
        };

        accepting.store(false, std::sync::atomic::Ordering::SeqCst);
        lanes.send(&alert(false), None);
        idle(&lanes).await;
        let owed = || async { db::recovery_owed(&store, id).await.unwrap().unwrap() };
        assert_eq!(owed().await, ["good"]);
        accepting.store(true, std::sync::atomic::Ordering::SeqCst);
        lanes.send(&recovery(id), None);
        idle(&lanes).await;
        assert_eq!(crate::testing::events(&good), ["down", "recovered"]);
        assert_eq!(crate::testing::events(&bad), Vec::<String>::new());

        // Both told this time, and one refuses the recovery.
        lanes.send(&alert(false), None);
        idle(&lanes).await;
        accepting.store(false, std::sync::atomic::Ordering::SeqCst);
        lanes.send(&recovery(id), None);
        idle(&lanes).await;
        assert_eq!(owed().await, ["bad"]);
        accepting.store(true, std::sync::atomic::Ordering::SeqCst);
        for _ in 0..2 {
            lanes.send(&recovery(id), None);
            idle(&lanes).await;
        }
        assert_eq!(owed().await, Vec::<String>::new());
        assert_eq!(crate::testing::events(&bad), ["down", "recovered"]);
        assert_eq!(crate::testing::events(&good).len(), 4);
    }

    /// The same down sent again and again behind a stuck channel waits once.
    /// One a full lane did not take is not waiting, and not owed a recovery.
    #[tokio::test]
    async fn a_stuck_channel_collects_one_copy_of_a_down() {
        // Accepts, reads nothing, answers nothing: the lane's worker stays
        // on its first delivery.
        let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let silent_url = format!("http://{}/hook", silent.local_addr().unwrap());
        let store = Store::in_memory().await;
        let mut lanes = lanes(&channels(&[("silent", &silent_url)]), &store);
        lanes.depth = 1;
        let alert = |incident| {
            Delivery::Down(Arc::new(DownAlert {
                incident: Some(incident),
                ..down("api", &[])
            }))
        };
        let queued = |lanes: &Lanes| {
            lanes.senders["silent"].max_capacity() - lanes.senders["silent"].capacity()
        };

        lanes.send(&alert(1), None);
        // Let the worker take it, so the queue's one place is free again.
        tokio::time::sleep(Duration::from_millis(200)).await;
        lanes.send(&alert(1), None);
        assert_eq!(queued(&lanes), 0, "already being delivered");
        lanes.send(&alert(2), None);
        lanes.send(&alert(2), None);
        assert_eq!(queued(&lanes), 1);
        lanes.send(&alert(3), None);
        assert_eq!(lock(&lanes.waiting).len(), 2, "the third found no room");
        lanes.workers.abort_all();
    }

    /// A silence that begins while a down is queued holds it.
    #[tokio::test]
    async fn a_silence_begun_during_the_window_holds_the_down() {
        let (url, sent) = crate::testing::webhook_sink().await;
        let (store, tx, _shutdown, task) = one_channel(&url, 1).await;
        tx.send(AlertMsg::Down(down("api", &["db"]))).unwrap();
        tx.send(AlertMsg::Down(down("web", &["db"]))).unwrap();
        let now = jiff::Timestamp::now().as_second();
        db::insert_silence(&store, "api", now + 3600, None)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(3000)).await;
        assert_eq!(
            crate::testing::told(&sent),
            [("down".to_owned(), "WEB".to_owned())]
        );
        task.abort();
    }

    /// The degraded and burn-rate alerts are marked once a channel took them,
    /// and only then; the recovery clears the degraded mark.
    #[tokio::test]
    async fn degraded_and_burn_alerts_stand_once_delivered() {
        let (url, sent, accepting) = crate::testing::webhook_switch().await;
        let (store, tx, _shutdown, task) = one_channel(&url, 0).await;
        let raise = |degraded: bool| {
            tx.send(if degraded {
                AlertMsg::Degraded(DegradedAlert {
                    id: "api".to_owned(),
                    name: "API".to_owned(),
                    latency_ms: Some(900),
                    detail: None,
                    notify: None,
                })
            } else {
                AlertMsg::Burn(BurnAlert {
                    id: "api".to_owned(),
                    name: "API".to_owned(),
                    burn_rate_x10: 200,
                    window: "1h",
                    exhausted_in_secs: None,
                    fast: true,
                    notify: None,
                })
            })
            .unwrap();
        };
        let settle = || tokio::time::sleep(Duration::from_millis(700));
        let stands = async |watch| alert_once::stands(&store, watch, "api").await;
        accepting.store(false, std::sync::atomic::Ordering::SeqCst);
        raise(true);
        raise(false);
        settle().await;
        assert!(!stands(Watch::Degraded).await && !stands(Watch::BurnFast).await);
        accepting.store(true, std::sync::atomic::Ordering::SeqCst);
        raise(true);
        raise(false);
        settle().await;
        assert!(stands(Watch::Degraded).await && stands(Watch::BurnFast).await);
        tx.send(AlertMsg::Recovered(RecoveredAlert {
            id: "api".to_owned(),
            name: "API".to_owned(),
            notify: None,
            incident: None,
            degraded: true,
        }))
        .unwrap();
        settle().await;
        assert!(!stands(Watch::Degraded).await);
        assert_eq!(
            crate::testing::events(&sent),
            ["degraded", "budget_burn", "recovered"]
        );
        task.abort();
    }

    /// A coalescer on one webhook channel, grouping over `window` seconds.
    async fn one_channel(
        url: &str,
        window: u64,
    ) -> (
        Store,
        mpsc::UnboundedSender<AlertMsg>,
        watch::Sender<bool>,
        JoinHandle<()>,
    ) {
        let config = Arc::new(
            crate::config::parse(&format!(
                r#"
                [page]
                [server]
                [alerts]
                group_window_secs = {window}
                [[channels]]
                name = "main"
                type = "webhook"
                url = "{url}"
                "#
            ))
            .unwrap(),
        );
        let store = Store::in_memory().await;
        let client = crate::http::client(None).unwrap();
        let notifier = crate::notifications::shared(&config, &client);
        let (_config_tx, config_rx) = watch::channel(config);
        let (tx, rx) = mpsc::unbounded_channel();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let task = spawn(config_rx, notifier, store.clone(), rx, shutdown_rx);
        (store, tx, shutdown_tx, task)
    }

    async fn incident(store: &Store, id: &str) -> i64 {
        db::insert_incident_start(store, id, None, None, None, &[], None, None)
            .await
            .unwrap()
    }

    /// Queued is not announced: a down whose only channel refuses it stays
    /// unannounced, so it is announced again later; with no channel to go
    /// to at all, it is settled at once.
    #[tokio::test]
    async fn a_down_is_announced_only_once_a_channel_took_it() {
        let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let refused = format!("http://{}/hook", closed.local_addr().unwrap());
        drop(closed);
        let (store, tx, _shutdown, task) = one_channel(&refused, 0).await;
        let refused_incident = incident(&store, "api").await;
        let nowhere_incident = incident(&store, "db").await;
        tx.send(AlertMsg::Down(DownAlert {
            incident: Some(refused_incident),
            down_for_secs: None,
            ..down("api", &[])
        }))
        .unwrap();
        tx.send(AlertMsg::Down(DownAlert {
            incident: Some(nowhere_incident),
            down_for_secs: None,
            notify: Some(Vec::new()),
            ..down("db", &[])
        }))
        .unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(
            !db::incident_notified(&store, refused_incident)
                .await
                .unwrap()
        );
        assert!(
            db::incident_notified(&store, nowhere_incident)
                .await
                .unwrap()
        );
        task.abort();
    }

    /// The window runs on its own: a dependent whose upstream stays quiet
    /// goes out when it ends, without another event to wake the coalescer;
    /// one whose upstream did alert is folded, and its incident settled.
    #[tokio::test]
    async fn a_held_down_leaves_when_its_window_ends_or_is_settled_folded() {
        let (url, sent) = crate::testing::webhook_sink().await;
        let (store, tx, _shutdown, task) = one_channel(&url, 1).await;
        tx.send(AlertMsg::Down(down("api", &["db"]))).unwrap();
        let started = std::time::Instant::now();
        while crate::testing::events(&sent).is_empty() {
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "the held down never left"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(crate::testing::events(&sent), ["down"]);

        let folded = incident(&store, "web").await;
        tx.send(AlertMsg::Down(down("cache", &[]))).unwrap();
        tx.send(AlertMsg::Down(DownAlert {
            incident: Some(folded),
            down_for_secs: None,
            ..down("web", &["cache"])
        }))
        .unwrap();
        tokio::time::sleep(Duration::from_millis(2500)).await;
        assert_eq!(crate::testing::events(&sent), ["down", "down"]);
        assert!(db::incident_notified(&store, folded).await.unwrap());
        task.abort();
    }
}
