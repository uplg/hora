//! Mutual surveillance: the outbound dead-man heartbeat, the peer watches, and
//! the quorum check that distinguishes a real peer outage from a network
//! partition.
//!
//! The wire is deliberately plain HTTP: a heartbeat is a `POST` to a URL (a
//! peer's `/api/push/{id}`, or any external receiver), and a witness query is a
//! `GET /healthz` whose JSON body carries this node's view of its peers. Nothing
//! here is a bespoke protocol, so any half-channel can terminate at an external
//! service (healthchecks.io, `UptimeRobot`) instead of another Hora.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::db::Store;
use futures_util::future::join_all;
use hora_notify::{AlertSeverity, Event};
use reqwest::Client;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tracing::{error, info, warn};

use super::wire::{HealthReport, HealthStatus, HeartbeatBody, PeerSeen, PeerState};
use crate::alert_once;
use crate::config::{Config, Health, Monitor, Peer};
use crate::connectivity::Connectivity;
use crate::db;
use crate::heartbeat::{Cadence, heartbeat_evaluation_for, heartbeat_expected_since};
use crate::notifications::Notifiers;
use crate::scheduler::{AlertCell, AlertLevel, AlertState, muted};

/// Floor on the scheduler-liveness tolerance, so a node whose fastest monitor
/// ticks very frequently is not flagged unhealthy by a momentary scheduling jitter.
const MIN_LIVENESS_TOLERANCE: i64 = 30;

/// How long a witness `/healthz` poll may take before it is treated as unreachable.
const WITNESS_TIMEOUT: Duration = Duration::from_secs(5);

/// How long an outbound heartbeat `POST` may take before it is abandoned.
const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(10);

/// Hard deadline for one whole round of outbound heartbeats (they are sent
/// concurrently, so this is one slow receiver's worth plus slack). The next
/// round is timed from when this one was due, not from its end, so a dead
/// receiver only delays the others when `interval_secs` is shorter than this.
const HEARTBEAT_ROUND_DEADLINE: Duration = Duration::from_secs(12);
const _: () = assert!(HEARTBEAT_ROUND_DEADLINE.as_secs() > HEARTBEAT_TIMEOUT.as_secs());

/// How often the first heartbeat is tried after startup, until it goes out
/// or one `interval_secs` has passed: a node that is back says so as soon as
/// its first check has run, not one interval later.
const STARTUP_RETRY: Duration = Duration::from_secs(2);

/// How often the channels are tried again while the heartbeat is withheld
/// because all of them fail (see [`retest_channels`]).
const CHANNEL_RETEST: Duration = Duration::from_mins(10);

/// How long "no witness answers either, so I am probably the one cut off" may
/// keep a peer's down quiet. An isolated node could not send the alert anyway;
/// one that can, after this long, is looking at a real outage - of the peer
/// and of its witnesses - and must say so.
const ISOLATION_MAX_SECS: i64 = 600;

/// The `meta` key prefix of the level a peer's watch last announced (the
/// peer's `listen_id` follows), so that a restart neither repeats a peer's
/// down nor loses its recovery.
pub(crate) const ALERT_META_PREFIX: &str = "peer_alert:";

/// A witness `/healthz` report is a small JSON object; cap the body so a
/// compromised peer can't stream hundreds of MB into memory within the timeout.
const MAX_REPORT_BYTES: usize = 64 * 1024;

// --- /healthz report ------------------------------------------------------

/// Build the `/healthz` report for the current configuration and scheduler state.
pub async fn report(store: &Store, config: &Config, last_tick: &AtomicU64) -> HealthReport {
    let now = jiff::Timestamp::now().as_second();
    let (scheduler_ok, last_tick_age) = scheduler_liveness(config, last_tick, now);
    let db_ok = db_ok(store).await;

    let mut peers = HashMap::new();
    for peer in config.peers.iter().filter(|peer| peer.is_watched()) {
        peers.insert(peer.id.clone(), peer_seen(store, peer, now).await);
    }

    let probes_ok = !crate::probe::local::recent(now);

    HealthReport {
        status: if scheduler_ok && db_ok && probes_ok {
            HealthStatus::Ok
        } else {
            HealthStatus::Degraded
        },
        scheduler_ok,
        db_ok,
        last_tick_age,
        probes_ok,
        id: config.health.as_ref().map(|health| health.id.clone()),
        peers,
    }
}

/// Whether the scheduler loop is demonstrably alive, plus the age of the last
/// tick. The liveness beacon (`last_tick`) advances at the cadence of the
/// *fastest* monitor (it is a `fetch_max` across all of them), so the tolerance is
/// derived from the smallest interval - not the largest, which would let a slow
/// daily monitor mask a wedged scheduler for hours. A loop also beats only between
/// two checks, so one that fails slowly beats at the pace of its timeouts
/// ([`longest_cycle`]). A node with no monitors has
/// nothing to go stale, so it is trivially alive.
pub(crate) fn scheduler_liveness(config: &Config, last_tick: &AtomicU64, now: i64) -> (bool, i64) {
    let last = last_tick.load(Ordering::Relaxed);
    if last == 0 {
        // Never ticked: at startup, "alive" only once there is nothing to warm up.
        return (config.monitors.is_empty(), -1);
    }
    let age = (now - i64::try_from(last).unwrap_or(i64::MAX)).max(0);
    let Some(fastest) = config.monitors.iter().map(longest_cycle).min() else {
        return (true, age);
    };
    let tolerance = i64::try_from(fastest.saturating_mul(2))
        .unwrap_or(i64::MAX)
        .max(MIN_LIVENESS_TOLERANCE);
    (age <= tolerance, age)
}

/// The longest a healthy loop goes between two ticks of `monitor`, in seconds:
/// its interval, or the time a check that fails by timeout takes with all its
/// retries when that is longer.
fn longest_cycle(monitor: &Monitor) -> u64 {
    let retries = monitor
        .spec
        .network()
        .map_or(0, |_| u64::from(monitor.probe_retries()));
    let check = monitor
        .timeout_secs
        .saturating_mul(retries + 1)
        .saturating_add(crate::probe::RETRY_DELAY.as_secs() * retries);
    monitor.interval_secs.max(check)
}

/// Whether the database answers a trivial query within a short timeout. A wedged
/// or locked database makes this false, which (with the scheduler check) stops the
/// outbound heartbeat - so the dead-man fires rather than a zombie pinging "ok".
pub(crate) async fn db_ok(store: &Store) -> bool {
    matches!(
        tokio::time::timeout(Duration::from_secs(2), store.ping()).await,
        Ok(Ok(()))
    )
}

/// This node's view of one peer, measured from its last *positive* heartbeat
/// (recorded misses are ignored, see [`db::last_heartbeat_time`]): `up` within the
/// expected interval, `down` once that lapses, `unknown` if never seen. `age` is
/// the seconds since that last real heartbeat, so it stays meaningful through an
/// outage instead of resetting on each recorded miss.
async fn peer_seen(store: &Store, peer: &Peer, now: i64) -> PeerSeen {
    let expect = i64::try_from(peer.expect_every_secs.unwrap_or(0)).unwrap_or(i64::MAX);
    match db::last_heartbeat_time(store, peer.listen_id()).await {
        Ok(Some(last)) => {
            let age = (now - last).max(0);
            PeerSeen {
                state: if now - last > expect {
                    PeerState::Down
                } else {
                    PeerState::Up
                },
                age,
            }
        }
        _ => PeerSeen {
            state: PeerState::Unknown,
            age: -1,
        },
    }
}

// --- Outbound heartbeat (the dead-man) ------------------------------------

/// Whether at least one notification channel still delivers: false only when
/// there are channels and every one of them has reached the watchdog's
/// failure threshold. A node without any channel has nothing to deliver
/// through, by choice: that is not a failure to report.
fn alerts_can_leave(channels: &[hora_notify::ChannelHealthEntry], threshold: u32) -> bool {
    channels.is_empty()
        || channels
            .iter()
            .any(|channel| channel.health.consecutive_failures < threshold.max(1))
}

/// Why Hora cannot alert by itself even with a channel that delivers: the
/// alert coalescer is gone, or no channel or no monitor survived the config
/// load. The heartbeat is withheld then, so the dead-man service alerts.
fn cannot_alert(config: &Config, health: &crate::self_check::SelfHealth) -> Option<&'static str> {
    if health.cannot_deliver() {
        return Some("the alert coalescer stopped, no alert can get out");
    }
    config
        .cannot_alert
        .then_some("no notification channel or no monitor could be loaded")
}

/// Send one message through every channel, to learn whether any delivers again.
/// Their failure counters only move when something is sent, so without this a
/// repaired channel would keep the heartbeat withheld until the next outage.
/// The message is only ever read when it got through, and says just that.
async fn retest_channels(notifier: &Notifiers) {
    notifier
        .load_full()
        .dispatch(
            Event::Alert {
                monitor: "hora",
                severity: AlertSeverity::Info,
                title: "notifications are delivered again",
                message: "Every notification channel was failing, so this node had stopped \
                          sending its heartbeat. It resumes.",
            },
            None,
        )
        .await;
}

/// Whether this node watches what it is asked to (its scheduler ticks, its
/// database answers, its checks run), with the age of the last tick. When
/// not, the reason is logged, unless `quiet`.
async fn watching(
    config: &Config,
    store: &Store,
    last_tick: &AtomicU64,
    now: i64,
    quiet: bool,
) -> Option<i64> {
    let (scheduler_ok, age) = scheduler_liveness(config, last_tick, now);
    let db_ok = db_ok(store).await;
    // Checks skipped for lack of descriptors or memory: this node
    // watches nothing for now, and must not say it is fine.
    let probes_ok = !crate::probe::local::recent(now);
    if scheduler_ok && db_ok && probes_ok {
        return Some(age);
    }
    if !quiet {
        warn!(
            scheduler_ok,
            db_ok, probes_ok, "heartbeat skipped: node unhealthy"
        );
    }
    None
}

/// Spawn the outbound heartbeat: every `health.interval_secs`, when this node is
/// locally healthy, `POST` a heartbeat to each peer's `ping_url` and to the
/// optional `heartbeat_url`. When unhealthy it stays silent - that silence is the
/// down signal the receiver detects. A shutdown signal stops it between ticks.
///
/// The first one does not wait for an interval: from startup it is tried
/// every [`STARTUP_RETRY`] and leaves as soon as the node is healthy (its
/// first check has run), so the receiver sees a restart end at once. The
/// cadence then runs from that heartbeat. A node still not healthy one
/// interval after startup is where it always was: silent, and saying why.
///
/// Unhealthy includes "no alert can get out": a node whose every notification
/// channel is failing still probes and still writes its history, but it can no
/// longer tell anyone about an outage - exactly the state a dead-man exists to
/// reveal. Its silence makes the peer (or the external watchdog) say so.
#[must_use]
pub fn spawn_heartbeat(
    config: watch::Receiver<Arc<Config>>,
    store: Store,
    client: Client,
    notifier: Notifiers,
    last_tick: Arc<AtomicU64>,
    self_health: Arc<crate::self_check::SelfHealth>,
    mut shutdown: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        // What the last heartbeat announced, sent again if the windows
        // cannot be read: to the peers a heartbeat without a list means
        // "nothing planned", and one failed read must not withdraw a window.
        let mut announced = HeartbeatBody::default();
        let mut due = Instant::now();
        // When to try the channels again, while all of them fail.
        let mut retest_at: Option<Instant> = None;
        let started = Instant::now();
        // Whether a round has gone out since startup.
        let mut sent = false;
        loop {
            // Re-read the interval each cycle so a changed `interval_secs` (or a
            // newly added/removed `[health]`) applies live without a restart.
            let interval = config
                .borrow()
                .health
                .as_ref()
                .map_or_else(|| Duration::from_mins(1), Health::interval);
            // From when the last round was due: what it took (up to its
            // deadline, with a dead receiver) must not stretch the cadence.
            let starting = |interval: Duration| !sent && started.elapsed() < interval;
            let wait = if starting(interval) {
                interval.min(STARTUP_RETRY)
            } else {
                interval
            };
            due = (due + wait).max(Instant::now());
            tokio::select! {
                () = tokio::time::sleep_until(due) => {}
                _ = shutdown.changed() => break,
            }
            let snapshot = config.borrow().clone();
            let Some(health) = snapshot.health.as_ref() else {
                continue;
            };

            let now = jiff::Timestamp::now().as_second();
            // Not being healthy yet is no news while the node starts: it is
            // said from the moment a heartbeat was due before this release.
            let starting = starting(health.interval());
            let Some(age) = watching(&snapshot, &store, &last_tick, now, starting).await else {
                continue;
            };
            let threshold = snapshot.alerts.channel_fail_threshold;
            let can_leave = || alerts_can_leave(&notifier.load().health_snapshot(), threshold);
            if !can_leave() {
                let now = Instant::now();
                if *retest_at.get_or_insert(now + CHANNEL_RETEST) <= now {
                    retest_channels(&notifier).await;
                    retest_at = Some(Instant::now() + CHANNEL_RETEST);
                }
                if !can_leave() {
                    warn!(
                        channels = notifier.load().len(),
                        "heartbeat skipped: every notification channel is failing, no alert can get out"
                    );
                    continue;
                }
            }
            retest_at = None;
            if let Some(reason) = cannot_alert(&snapshot, &self_health) {
                if !starting {
                    warn!("heartbeat skipped: {reason}");
                }
                continue;
            }

            let digest = format!("ok mon={} tick={}s", snapshot.monitors.len(), age.max(0));
            match crate::planned::announcements(&store, &snapshot, now).await {
                Ok(maintenance) => announced = HeartbeatBody { maintenance },
                Err(err) => warn!("cannot read the planned maintenance windows: {err:#}"),
            }
            // The peers are told what is planned; the extra dead-man target
            // is not a Hora and gets the bare ping it always got.
            let body = (!announced.maintenance.is_empty()).then_some(&announced);
            let targets = snapshot
                .peers
                .iter()
                .filter_map(|peer| {
                    peer.ping_url.as_ref().map(|url| {
                        (
                            url.as_ref(),
                            peer.ping_token.as_ref().map(AsRef::as_ref),
                            body,
                        )
                    })
                })
                .chain(
                    health
                        .heartbeat_url
                        .as_ref()
                        .map(|url| (url.as_ref(), None, None)),
                );
            // Concurrently, under one deadline: sequential 10 s timeouts would
            // let a single dead receiver push every other heartbeat late.
            let round = join_all(
                targets
                    .map(|(url, token, body)| send_heartbeat(&client, url, token, &digest, body)),
            );
            if tokio::time::timeout(HEARTBEAT_ROUND_DEADLINE, round)
                .await
                .is_err()
            {
                warn!("heartbeat round abandoned past its deadline");
            }
            sent = true;
        }
    })
}

/// Fire one heartbeat: `POST {url}?status=up&msg={digest}` with the token (if any)
/// in the `X-Push-Token` header, so it stays out of the receiver's access logs.
/// Fire-and-forget: a failure is logged (without the URL, which may carry
/// credentials) and the next tick tries again.
///
/// `body` carries the planned maintenance windows, as JSON, when there are
/// any: a receiver that does not know about them (Hora 0.11, an external
/// dead-man service) reads the query string and never the body, so the
/// heartbeat counts for it exactly as before.
async fn send_heartbeat(
    client: &Client,
    url: &str,
    token: Option<&str>,
    digest: &str,
    body: Option<&HeartbeatBody>,
) {
    let mut request = client
        .post(url)
        .query(&[("status", "up"), ("msg", digest)])
        .timeout(HEARTBEAT_TIMEOUT);
    if let Some(body) = body {
        request = request.json(body);
    }
    if let Some(token) = token {
        request = request.header(crate::mesh::wire::PUSH_TOKEN_HEADER, token);
    }
    match request.send().await {
        Ok(response) if response.status().is_success() => {}
        Ok(response) => warn!(status = %response.status(), "heartbeat ping rejected"),
        // The error Display embeds the URL (possibly with credentials), so omit it.
        Err(_err) => warn!("heartbeat ping failed (network error)"),
    }
}

// --- Peer watches (the inbound side, with quorum) -------------------------

/// The quorum verdict for a peer this node can no longer reach.
#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    /// No witness vouches for it (or none to consult): a real outage.
    Confirmed,
    /// A witness still sees it up: a partition on the local-to-peer link.
    Partition(String),
    /// Not one witness answered: this node is likely the isolated one.
    Isolated,
}

/// Spawn the watch task for one peer (the IN side). The supervisor owns these and
/// reconciles them on config reload, so adding, removing or changing a peer takes
/// effect without a restart (the captured `peer` is replaced by a fresh task,
/// which picks up the previous one's alert state from `alert_state`).
#[must_use]
#[expect(
    clippy::too_many_arguments,
    reason = "what the supervisor shares with each watch"
)]
pub(crate) fn spawn_watch(
    peer: Peer,
    config: watch::Receiver<Arc<Config>>,
    store: Store,
    client: Client,
    notifier: Notifiers,
    alert_state: AlertCell,
    connectivity: Arc<Connectivity>,
    mut shutdown: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        // `is_watched()` guarantees `expect_every_secs` is set.
        let expect = peer.expect_every_secs.unwrap_or(60);
        let started = jiff::Timestamp::now().as_second();
        // A peer that never pinged at all is judged from when its first
        // heartbeat was expected (persisted across restarts), not left unknown.
        let expected_since = heartbeat_expected_since(&store, peer.listen_id(), started).await;
        let mut ticker = tokio::time::interval(Duration::from_secs(expect));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let saved = load_level(&store, &peer).await;
        // The previous task's state, or what the previous run last announced.
        let state = alert_state.get().unwrap_or_else(|| {
            let mut state = AlertState::default();
            state.level = saved;
            state
        });
        let mut watch = PeerWatch {
            cadence: Cadence::Every(expect),
            peer,
            config,
            store,
            client,
            notifier,
            started,
            expected_since,
            state,
            isolated_since: None,
            alert_state,
            connectivity,
            saved,
        };

        loop {
            tokio::select! {
                _ = ticker.tick() => {}
                _ = shutdown.changed() => break,
            }
            watch.tick().await;
            watch.save_level().await;
        }
    })
}

/// The level the previous run last announced for `peer`. Unreadable, it counts
/// as nothing announced: at worst a down is announced twice.
async fn load_level(store: &Store, peer: &Peer) -> AlertLevel {
    let key = format!("{ALERT_META_PREFIX}{}", peer.listen_id());
    match db::meta_get(store, &key).await {
        Ok(Some(level)) if level == "down" => AlertLevel::Down,
        Ok(Some(level)) if level == "partition" => AlertLevel::Partition,
        Ok(_) => AlertLevel::Healthy,
        Err(err) => {
            warn!(peer = %peer.id, "cannot read what was last announced for the peer: {err:#}");
            AlertLevel::Healthy
        }
    }
}

/// One peer's watch between two ticks.
struct PeerWatch {
    peer: Peer,
    config: watch::Receiver<Arc<Config>>,
    store: Store,
    client: Client,
    notifier: Notifiers,
    cadence: Cadence,
    /// When this watch started: heartbeats within `grace_secs` of it are not
    /// alerted, so a node whose persisted history looks instantly stale after a
    /// restart (e.g. both peers rebooting together) doesn't fire a false down.
    started: i64,
    expected_since: i64,
    state: AlertState,
    /// Since when no witness answers, while the peer is down: nothing is
    /// announced for it until [`ISOLATION_MAX_SECS`]. Beside the level and
    /// not one of its values: it replaces nothing that was announced, so a
    /// partition already reported is neither reported again after it nor
    /// left without its recovery.
    isolated_since: Option<i64>,
    connectivity: Arc<Connectivity>,
    /// Where `state` outlives this task.
    alert_state: AlertCell,
    /// The level the database holds, which outlives the process.
    saved: AlertLevel,
}

impl PeerWatch {
    /// Look at the peer's heartbeats once and announce what changed.
    async fn tick(&mut self) {
        let now = jiff::Timestamp::now().as_second();
        // `None` = never pinged and not yet late (or a read error): nothing
        // to react to.
        let evaluation = heartbeat_evaluation_for(
            &self.store,
            self.peer.listen_id(),
            &self.cadence,
            self.expected_since,
            None,
            // Its heartbeats could not come in while this host was offline.
            Some((
                &self.connectivity,
                crate::heartbeat::grace_secs(self.peer.expect_every_secs.unwrap_or(60)),
            )),
            // A peer's watch ticks at its own heartbeat cadence already.
            0,
            now,
        )
        .await;
        let Some(outcome) = evaluation.and_then(|evaluation| evaluation.outcome) else {
            return;
        };

        // Muted by a maintenance window (the config's, one planned here,
        // or one this very peer announced before going down) or an ad-hoc
        // silence, exactly like a monitor: the miss is still recorded,
        // only alerts are skipped. The streak starts over, so a peer
        // still silent when the window ends is confirmed and announced
        // from there, as a down that just began - and one miss after it is
        // not added to those from before.
        if muted(&self.store, &self.config, self.peer.listen_id()).await {
            // The counters only: the level, and so a recovery still owed, stay.
            let _ = self.state.observe_up();
            self.isolated_since = None;
            self.alert_state.set(self.state);
            return;
        }
        let snapshot = self.config.borrow().clone();

        if outcome.is_up() {
            self.isolated_since = None;
            if self.state.observe_up() {
                info!(peer = %self.peer.id, "peer recovered");
                let recovered = Event::Recovered {
                    monitor: &self.peer.name,
                    local_only: false,
                };
                // Not delivered: still owed, at the next heartbeat.
                if self.dispatch(recovered).await {
                    self.state.level = AlertLevel::Healthy;
                }
            }
            self.alert_state.set(self.state);
            return;
        }

        let confirmed = self.state.observe_down(snapshot.peer_fail_threshold());
        self.alert_state.set(self.state);
        // Hold off during the post-startup grace window (see `started`).
        let grace = snapshot
            .health
            .as_ref()
            .map_or(0, |health| health.grace_secs);
        let in_grace = now - self.started < i64::try_from(grace).unwrap_or(0);
        if !confirmed || in_grace {
            return;
        }

        // Confirmed down by the local view; consult witnesses before alerting if
        // quorum is on. Re-evaluated every tick until it resolves (so a partition
        // that becomes a real outage escalates).
        let verdict = if snapshot.health.as_ref().is_some_and(|health| health.quorum) {
            confirm_down(&self.client, &snapshot, &self.peer).await
        } else {
            Verdict::Confirmed
        };
        self.announce(&outcome, verdict, now).await;
        self.alert_state.set(self.state);
    }

    /// Act on the quorum verdict for a peer confirmed down locally, moving the
    /// state to the level announced - once a channel took the announcement:
    /// one that failed everywhere is made again at the next tick. A suppressed
    /// state (partition, isolation) is announced once, not on every tick it
    /// persists.
    async fn announce(&mut self, outcome: &crate::probe::Outcome, verdict: Verdict, now: i64) {
        let note = match verdict {
            Verdict::Confirmed => {
                self.isolated_since = None;
                None
            }
            Verdict::Partition(witness) => {
                self.isolated_since = None;
                if self.state.level != AlertLevel::Partition {
                    warn!(peer = %self.peer.id, %witness, "peer unreachable but a witness sees it up: treating as a partition, not an outage");
                    let degraded = Event::PeerLinkDegraded {
                        peer: &self.peer.name,
                        witness: &witness,
                    };
                    if self.dispatch(degraded).await {
                        self.state.level = AlertLevel::Partition;
                    }
                }
                return;
            }
            Verdict::Isolated => {
                if self.isolated_since.is_none() {
                    warn!(peer = %self.peer.id, "peer down but no witness reachable: possible local isolation, not alerting for now");
                }
                let since = *self.isolated_since.get_or_insert(now);
                if now - since < ISOLATION_MAX_SECS {
                    return;
                }
                Some("no witness answers either: this node may be the one cut off")
            }
        };
        error!(peer = %self.peer.id, note, "peer down");
        let down = Event::Down {
            monitor: &self.peer.name,
            error: outcome.error.as_deref(),
            cause: None,
            impacted: &[],
            vantage: note,
            event: None,
            local_only: false,
            down_for_secs: None,
        };
        if self.dispatch(down).await {
            self.state.level = AlertLevel::Down;
        }
    }

    /// Deliver an event to the peer's routed channels (or all, if unrouted).
    /// Whether one of them took it (or there is none to take it).
    async fn dispatch(&self, event: Event<'_>) -> bool {
        let routes = self.peer.notify.as_deref();
        alert_once::dispatch(&self.notifier, event, routes, &self.peer.id).await
    }

    /// Bring the database to the level last announced. Called on every tick,
    /// so a write that failed is made again.
    async fn save_level(&mut self) {
        let level = self.state.level;
        if level == self.saved {
            return;
        }
        let key = format!("{ALERT_META_PREFIX}{}", self.peer.listen_id());
        let written = match level {
            AlertLevel::Down => db::meta_set(&self.store, &key, "down").await,
            AlertLevel::Partition => db::meta_set(&self.store, &key, "partition").await,
            AlertLevel::Healthy | AlertLevel::Degraded => db::meta_delete(&self.store, &key).await,
        };
        match written {
            Ok(()) => self.saved = level,
            Err(err) => {
                warn!(peer = %self.peer.id, "cannot record what was announced for the peer: {err:#}");
            }
        }
    }
}

/// Ask the other peers whether they still see `target`. Witnesses are the peers
/// (other than the target) with a `/healthz` ([`Peer::effective_witness_url`]:
/// Hora nodes, never an external receiver): if any reports the target
/// up, this is a partition; if none answers at all, this node is likely isolated;
/// otherwise the outage is confirmed. With no witnesses to consult it is confirmed
/// (the honest two-node behaviour).
async fn confirm_down(client: &Client, config: &Config, target: &Peer) -> Verdict {
    let witnesses: Vec<(&str, String)> = config
        .peers
        .iter()
        .filter(|peer| peer.id != target.id)
        .filter_map(|peer| Some((peer.name.as_str(), peer.effective_witness_url()?)))
        .collect();
    if witnesses.is_empty() {
        return Verdict::Confirmed;
    }

    // Poll every witness concurrently, so one slow node can't delay the verdict.
    let polls = witnesses
        .iter()
        .map(|(name, url)| async move { (*name, ask_witness(client, url).await) });
    let answers = join_all(polls).await;

    let sees_it_up = |report: &HealthReport| {
        report
            .peers
            .get(&target.id)
            .is_some_and(|view| view.state == PeerState::Up)
    };
    let vouching = answers.iter().find(
        |(_, answer)| matches!(answer, Witness::Answered(Some(report)) if sees_it_up(report)),
    );
    if let Some((name, _)) = vouching {
        Verdict::Partition((*name).to_owned())
    } else if answers
        .iter()
        .all(|(_, answer)| matches!(answer, Witness::Silent))
    {
        Verdict::Isolated
    } else {
        Verdict::Confirmed
    }
}

/// What came back from a witness.
enum Witness {
    /// No HTTP answer at all.
    Silent,
    /// It answered, so this node is not cut off - whatever the status, and
    /// whether or not the body was a report to read.
    Answered(Option<HealthReport>),
}

/// Fetch a witness's `/healthz`. The status does not matter: a degraded node
/// answers 503 with its report all the same, and still sees its peers.
async fn ask_witness(client: &Client, url: &str) -> Witness {
    let Ok(mut response) = client.get(url).timeout(WITNESS_TIMEOUT).send().await else {
        return Witness::Silent;
    };
    let report = crate::http::read_capped(&mut response, MAX_REPORT_BYTES)
        .await
        .ok()
        .filter(|body| !body.truncated)
        .and_then(|body| serde_json::from_slice(&body.bytes).ok());
    Witness::Answered(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the channels' counters cannot tell: a dead coalescer, or a load
    /// that kept no channel or no monitor, withholds the heartbeat too.
    #[test]
    fn a_node_that_cannot_alert_withholds_its_heartbeat() {
        let health = crate::self_check::SelfHealth::default();
        let fine = crate::config::parse_lenient("[page]\n[server]\n").unwrap();
        assert_eq!(cannot_alert(&fine, &health), None);
        // A webhook without its URL: the only channel is not loaded.
        let lost = crate::config::parse_lenient(
            "[page]\n[server]\n[[channels]]\nname = \"w\"\ntype = \"webhook\"\n",
        )
        .unwrap();
        assert!(cannot_alert(&lost, &health).is_some_and(|why| why.contains("no notification")));
        health.coalescer_died();
        assert!(cannot_alert(&fine, &health).is_some_and(|why| why.contains("coalescer")));
    }

    #[test]
    fn the_dead_man_goes_silent_when_no_channel_delivers() {
        let entry = |name: &str, failures| hora_notify::ChannelHealthEntry {
            name: name.to_owned(),
            health: hora_notify::ChannelHealth {
                consecutive_failures: failures,
                ..hora_notify::ChannelHealth::default()
            },
        };
        // No channel configured: nothing to judge.
        assert!(alerts_can_leave(&[], 3));
        // One channel still delivering is enough.
        assert!(alerts_can_leave(&[entry("ntfy", 5), entry("mail", 2)], 3));
        assert!(alerts_can_leave(&[entry("ntfy", 0)], 3));
        // Every channel at the watchdog threshold: nothing gets out.
        assert!(!alerts_can_leave(&[entry("ntfy", 3), entry("mail", 9)], 3));
        assert!(!alerts_can_leave(&[entry("ntfy", 1)], 0));
    }

    use crate::config;

    async fn insert(store: &Store, id: &str, time: i64, status: i64) {
        sqlx::query(
            "INSERT INTO checks (time, monitor_id, status, latency_ms, status_code, error) \
             VALUES (?, ?, ?, NULL, NULL, NULL)",
        )
        .bind(time)
        .bind(id)
        .bind(status)
        .execute(store.sqlx())
        .await
        .expect("insert check");
    }

    fn cfg(toml: &str) -> Config {
        config::parse(toml).expect("valid config")
    }

    #[test]
    fn liveness_alive_without_monitors() {
        let config = cfg("[page]\n[server]\n");
        let (ok, age) = scheduler_liveness(&config, &AtomicU64::new(0), 1000);
        assert!(ok);
        assert_eq!(age, -1);
    }

    #[test]
    fn liveness_uses_fastest_interval_and_warms_up() {
        let config = cfg("[page]\n[server]\n\
             [[monitors]]\nid=\"slow\"\nname=\"S\"\ntarget=\"https://e.com\"\ninterval_secs=86400\n\
             [[monitors]]\nid=\"fast\"\nname=\"F\"\ntarget=\"https://e.com\"\ninterval_secs=30\n");
        // Fresh tick: age 10 <= 2*min(30)=60 -> alive (the slow monitor must not relax it).
        let tick = AtomicU64::new(1000);
        assert_eq!(scheduler_liveness(&config, &tick, 1010), (true, 10));
        // Stale: age 200 > 60 -> not alive, even though it is well within the slow interval.
        assert!(!scheduler_liveness(&config, &tick, 1200).0);
        // Never ticked while monitors exist -> warming up, not alive.
        assert_eq!(
            scheduler_liveness(&config, &AtomicU64::new(0), 1000),
            (false, -1)
        );
    }

    #[tokio::test]
    async fn peer_seen_reflects_freshness_and_status() {
        let store = Store::in_memory().await;
        let base = cfg("[page]\n[server]\n[health]\nid=\"a\"\n\
             [[peers]]\nid=\"x\"\nname=\"X\"\nexpect_every_secs=100\n\
             listen_token=\"a-long-enough-listen-token\"\n");
        let mut peer = base.peers[0].clone();
        let now = 1_000_000;

        // Never seen.
        peer.id = "never".to_owned();
        assert_eq!(
            peer_seen(&store, &peer, now).await.state,
            PeerState::Unknown
        );

        // Recent up ping.
        peer.id = "up".to_owned();
        insert(&store, "up", now - 10, 1).await;
        let seen = peer_seen(&store, &peer, now).await;
        assert_eq!(seen.state, PeerState::Up);
        assert_eq!(seen.age, 10);

        // A lone recorded miss (no positive heartbeat ever) is still unknown:
        // staleness is measured from real heartbeats, not from recorded misses.
        peer.id = "miss".to_owned();
        insert(&store, "miss", now - 1, 0).await;
        assert_eq!(
            peer_seen(&store, &peer, now).await.state,
            PeerState::Unknown
        );

        // Stale up ping, with a fresh miss on top: age is measured from the last
        // real heartbeat (200s), so it is down despite the recent miss row.
        peer.id = "stale".to_owned();
        insert(&store, "stale", now - 200, 1).await;
        insert(&store, "stale", now - 1, 0).await;
        assert_eq!(peer_seen(&store, &peer, now).await.state, PeerState::Down);
        assert_eq!(peer_seen(&store, &peer, now).await.age, 200);
    }

    #[tokio::test]
    async fn report_includes_watched_peers_and_status() {
        let store = Store::in_memory().await;
        let config = cfg("[page]\n[server]\n[health]\nid=\"hora-a\"\n\
             [[peers]]\nid=\"hora-b\"\nname=\"B\"\nexpect_every_secs=100\n\
             listen_token=\"a-long-enough-listen-token\"\n\
             [[peers]]\nid=\"hc\"\nname=\"HC\"\nping_url=\"https://hc-ping.com/x\"\n");
        let report = report(&store, &config, &AtomicU64::new(0)).await;
        assert_eq!(report.id.as_deref(), Some("hora-a"));
        assert!(report.db_ok);
        // No monitors -> scheduler trivially alive, so status is ok.
        assert_eq!(report.status, HealthStatus::Ok);
        // Only the watched peer (hora-b) appears; the OUT-only peer (hc) does not.
        assert!(report.peers.contains_key("hora-b"));
        assert!(!report.peers.contains_key("hc"));
        assert_eq!(report.peers["hora-b"].state, PeerState::Unknown);
    }

    /// Node `yuki` watching its peer on `frank` every second, alerting on
    /// the first missed heartbeat, through a webhook at `hook`. The peer may
    /// announce up to 15 minutes of maintenance.
    fn watching_config(hook: &str) -> Config {
        cfg(&format!(
            r#"
            [page]
            [server]
            [alerts]
            fail_threshold = 1
            [health]
            id = "hora-yuki"
            grace_secs = 0
            [[channels]]
            name = "hook"
            type = "webhook"
            url = "{hook}"
            [[peers]]
            id = "hora-frank"
            name = "Frank"
            listen_id = "frank-in"
            expect_every_secs = 1
            listen_token = "a-long-enough-listen-token"
            host = "frank"
            accept_maintenance_secs = 900
            "#
        ))
    }

    /// The peer heartbeats, announcing its reboot: a window under way that
    /// lasts `secs` more seconds. Then its watch starts. Also returns the
    /// second (unix) the window ends at.
    async fn watch_through_a_window(
        store: &Store,
        config: &Config,
        secs: i64,
    ) -> (JoinHandle<()>, watch::Sender<bool>, i64) {
        let now = jiff::Timestamp::now().as_second();
        db::insert_push(
            store,
            "frank-in",
            crate::status::CheckStatus::Up,
            None,
            None,
        )
        .await
        .unwrap();
        let applied = crate::planned::apply_announcement(
            store,
            &config.peers[0],
            true,
            &[crate::mesh::wire::AnnouncedWindow {
                id: 1,
                starts_at: now - 1,
                ends_at: now + secs,
                reason: "kernel reboot".to_owned(),
                host: Some("frank".to_owned()),
            }],
            now,
        )
        .await
        .unwrap();
        assert_eq!(applied.accepted.len(), 1);
        let client = crate::http::client(None).unwrap();
        let (_config_tx, config_rx) = watch::channel(Arc::new(config.clone()));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let task = spawn_watch(
            config.peers[0].clone(),
            config_rx.clone(),
            store.clone(),
            client.clone(),
            crate::notifications::shared(config, &client),
            AlertCell::default(),
            Connectivity::online(config_rx, store.clone()),
            shutdown_rx,
        );
        (task, shutdown_tx, now + secs)
    }

    /// The peer said it would be down for a few seconds and is still silent
    /// when they are over: nothing during the window, "peer down" after it.
    #[tokio::test]
    async fn a_peer_still_silent_after_its_window_is_announced() {
        let (hook, posts) = crate::testing::webhook_sink().await;
        let config = watching_config(&hook);
        let store = Store::in_memory().await;
        let (task, _shutdown, ends_at) = watch_through_a_window(&store, &config, 4).await;

        // It has gone silent, and the watch sees it - and says nothing until
        // the window is over. Timed against the window itself: a sleep meant
        // to end inside it runs past its end on a loaded machine.
        let mut missed_in_window = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(14);
        while crate::testing::events(&posts).is_empty() && tokio::time::Instant::now() < deadline {
            if !missed_in_window && jiff::Timestamp::now().as_second() < ends_at {
                let checks = db::recent_checks(&store, "frank-in", 10).await.unwrap();
                missed_in_window = checks
                    .iter()
                    .any(|check| check.status == crate::status::CheckStatus::Down);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let announced_at = jiff::Timestamp::now().as_second();
        assert!(
            missed_in_window,
            "the missed heartbeats are recorded while the window lasts"
        );

        // The window is over and the peer is not back: the alert went out,
        // and not a second before.
        assert_eq!(crate::testing::events(&posts), ["down"]);
        assert!(
            announced_at >= ends_at,
            "announced {} s before the window ended",
            ends_at - announced_at
        );
        assert_eq!(posts.lock().unwrap()[0]["monitor"], "Frank");

        // And when it comes back, so does its recovery.
        db::insert_push(
            &store,
            "frank-in",
            crate::status::CheckStatus::Up,
            None,
            None,
        )
        .await
        .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while crate::testing::events(&posts).len() < 2 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(crate::testing::events(&posts), ["down", "recovered"]);
        task.abort();
    }

    /// The peer is back, heartbeating, before its window ends: no alert
    /// then, none when the window ends, and no recovery of a down nobody
    /// was told about.
    #[tokio::test]
    async fn a_peer_back_before_its_window_ends_is_never_announced() {
        let (hook, posts) = crate::testing::webhook_sink().await;
        let config = watching_config(&hook);
        let store = Store::in_memory().await;
        let (task, _shutdown, _ends_at) = watch_through_a_window(&store, &config, 4).await;

        // Silent for a while inside the window...
        tokio::time::sleep(Duration::from_millis(2500)).await;
        // ...then heartbeating again, through its end and past it.
        let beating = {
            let store = store.clone();
            tokio::spawn(async move {
                loop {
                    db::insert_push(
                        &store,
                        "frank-in",
                        crate::status::CheckStatus::Up,
                        None,
                        None,
                    )
                    .await
                    .unwrap();
                    tokio::time::sleep(Duration::from_millis(300)).await;
                }
            })
        };
        tokio::time::sleep(Duration::from_secs(6)).await;
        assert_eq!(crate::testing::events(&posts), Vec::<String>::new());
        // The watch was awake all along: silent again, the peer is announced.
        beating.abort();
        let started = std::time::Instant::now();
        while crate::testing::events(&posts).is_empty() {
            assert!(started.elapsed() < Duration::from_secs(20), "never told");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        task.abort();
    }

    /// A node that starts sends its first heartbeat once its first check
    /// has run, not one interval later; the next one is an interval away.
    #[tokio::test]
    async fn the_first_heartbeat_does_not_wait_for_an_interval() {
        let (hook, _json) = crate::testing::webhook_sink().await;
        let (peer_hook, posts) = crate::testing::webhook_sink().await;
        let config = cfg(&format!(
            r#"
            [page]
            [server]
            [health]
            id = "hora-frank"
            host = "frank"
            interval_secs = 3600
            heartbeat_url = "{hook}"
            [[peers]]
            id = "hora-yuki"
            name = "Yuki"
            ping_url = "{peer_hook}"
            ping_token = "a-long-enough-ping-token"
            [[monitors]]
            id = "api"
            name = "API"
            target = "https://e.com"
            interval_secs = 60
            "#
        ));
        let store = Store::in_memory().await;
        let client = crate::http::client(None).unwrap();
        // Something planned, so that the heartbeat has a body the sink records.
        let now = jiff::Timestamp::now().as_second();
        crate::planned::plan(
            &store,
            &config,
            crate::planned::Plan {
                host: Some("frank"),
                starts_at: Some(&(now + 3600).to_string()),
                duration: "10m",
                reason: "kernel reboot",
                ..crate::planned::Plan::default()
            },
            now,
        )
        .await
        .unwrap();

        let (_config_tx, config_rx) = watch::channel(Arc::new(config.clone()));
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        let last_tick = Arc::new(AtomicU64::new(0));
        let task = spawn_heartbeat(
            config_rx,
            store.clone(),
            client.clone(),
            crate::notifications::shared(&config, &client),
            Arc::clone(&last_tick),
            Arc::default(),
            shutdown_rx,
        );
        // No check has run yet: nothing leaves, however often it is tried.
        tokio::time::sleep(STARTUP_RETRY * 2 + Duration::from_millis(500)).await;
        assert!(posts.lock().unwrap().is_empty());
        // The first check: the heartbeat follows within a retry.
        last_tick.store(u64::try_from(now).unwrap(), Ordering::Relaxed);
        let deadline = tokio::time::Instant::now() + STARTUP_RETRY * 3;
        while posts.lock().unwrap().is_empty() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(posts.lock().unwrap().len(), 1);
        // And then at its cadence, not at the startup's.
        tokio::time::sleep(STARTUP_RETRY * 2).await;
        task.abort();
        assert_eq!(posts.lock().unwrap().len(), 1);
    }

    /// The heartbeat a node sends while something is planned carries it, to
    /// the peers and to them only; with nothing planned it is the bare ping
    /// 0.11 sent.
    #[tokio::test]
    async fn the_heartbeat_carries_the_planned_windows() {
        let (peer_hook, peer_posts) = crate::testing::webhook_sink().await;
        let (other_hook, other_posts) = crate::testing::webhook_sink().await;
        let config = cfg(&format!(
            r#"
            [page]
            [server]
            [health]
            id = "hora-frank"
            host = "frank"
            interval_secs = 1
            heartbeat_url = "{other_hook}"
            [[peers]]
            id = "hora-yuki"
            name = "Yuki"
            ping_url = "{peer_hook}"
            ping_token = "a-long-enough-ping-token"
            "#
        ));
        let store = Store::in_memory().await;
        let client = crate::http::client(None).unwrap();

        // Nothing planned: no body at all (the sinks only record JSON).
        send_heartbeat(&client, &peer_hook, Some("token"), "ok", None).await;
        assert!(peer_posts.lock().unwrap().is_empty());

        let now = jiff::Timestamp::now().as_second();
        let planned = crate::planned::plan(
            &store,
            &config,
            crate::planned::Plan {
                host: Some("frank"),
                starts_at: Some(&(now + 3600).to_string()),
                duration: "10m",
                reason: "kernel reboot",
                ..crate::planned::Plan::default()
            },
            now,
        )
        .await
        .unwrap();

        let (_config_tx, config_rx) = watch::channel(Arc::new(config.clone()));
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        let task = spawn_heartbeat(
            config_rx,
            store.clone(),
            client.clone(),
            crate::notifications::shared(&config, &client),
            Arc::new(AtomicU64::new(0)),
            Arc::default(),
            shutdown_rx,
        );
        let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
        while peer_posts.lock().unwrap().is_empty() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        task.abort();
        let posts = peer_posts.lock().unwrap();
        assert_eq!(
            posts.first().expect("a heartbeat with a body"),
            &serde_json::json!({"maintenance": [{
                "id": planned.window.id,
                "starts_at": now + 3600,
                "ends_at": now + 4200,
                "reason": "kernel reboot",
                "host": "frank"
            }]})
        );
        // The receiver reads it back as the wire type.
        let body: HeartbeatBody = serde_json::from_value(posts[0].clone()).unwrap();
        assert_eq!(body.maintenance[0].host.as_deref(), Some("frank"));
        // The external dead-man target is not told.
        assert!(other_posts.lock().unwrap().is_empty());
    }

    /// A monitor that fails by timeout ticks at the pace of its timeouts, not
    /// of its interval: the node used to call itself unhealthy meanwhile.
    #[test]
    fn a_slow_check_is_not_a_wedged_scheduler() {
        let config = |interval: u64, more: &str| {
            cfg(&format!(
                "[page]\n[server]\n[[monitors]]\nid=\"a\"\nname=\"A\"\n\
                 target=\"https://e.com\"\ninterval_secs={interval}\n{more}\n"
            ))
        };
        // 30 s, twice (the default retry), a second apart: 61 s a cycle.
        let slow = config(20, "timeout_secs = 30");
        assert_eq!(longest_cycle(&slow.monitors[0]), 61);
        let tick = AtomicU64::new(1000);
        assert!(scheduler_liveness(&slow, &tick, 1000 + 122).0);
        assert!(!scheduler_liveness(&slow, &tick, 1000 + 123).0);
        // The interval stays the measure where it is the longer one.
        assert_eq!(
            longest_cycle(&config(60, "timeout_secs = 5").monitors[0]),
            60
        );
    }

    /// An HTTP server answering every request the same. Returns its URL.
    async fn answering(status: &'static str, body: String) -> String {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/healthz", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut request = [0; 4096];
                let _ = socket.read(&mut request).await;
                let reply = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(reply.as_bytes()).await;
            }
        });
        url
    }

    /// A URL nothing listens on.
    async fn nobody() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        format!("http://{}/healthz", listener.local_addr().unwrap())
    }

    /// The `/healthz` body of a witness that sees `hora-frank` as `state`.
    fn witness_report(status: &str, state: &str) -> String {
        serde_json::json!({
            "status": status, "scheduler_ok": true, "db_ok": true, "last_tick_age": 1,
            "id": "hora-w", "peers": {"hora-frank": {"state": state, "age": 5}},
        })
        .to_string()
    }

    /// [`watching_config`] with quorum on, and one more `[[peers]]` entry per
    /// witness URL.
    fn quorum_config(hook: &str, witnesses: &[String]) -> Config {
        let mut config = watching_config(hook);
        config.health.as_mut().unwrap().quorum = true;
        for (n, url) in witnesses.iter().enumerate() {
            let mut witness = config.peers[0].clone();
            witness.id = format!("w{n}");
            witness.name = format!("Witness {n}");
            witness.listen_id = None;
            witness.expect_every_secs = None;
            witness.witness_url = Some(crate::config::Secret(url.clone()));
            config.peers.push(witness);
        }
        config
    }

    async fn verdict(witnesses: &[String]) -> Verdict {
        let config = quorum_config("http://127.0.0.1:1/", witnesses);
        let client = crate::http::client(None).unwrap();
        confirm_down(&client, &config, &config.peers[0]).await
    }

    #[tokio::test]
    async fn witnesses_decide_between_outage_partition_and_isolation() {
        const DEGRADED: &str = "503 Service Unavailable";
        let sees = |state| witness_report("ok", state);
        // Nobody to ask: the two-node case.
        assert_eq!(verdict(&[]).await, Verdict::Confirmed);

        let up = answering("200 OK", sees("up")).await;
        let down = answering("200 OK", sees("down")).await;
        let partition = Verdict::Partition("Witness 1".to_owned());
        assert_eq!(verdict(&[down.clone(), up]).await, partition);
        assert_eq!(
            verdict(std::slice::from_ref(&down)).await,
            Verdict::Confirmed
        );

        // A degraded node answers 503, and its report counts all the same.
        let degraded = answering(DEGRADED, witness_report("degraded", "up")).await;
        assert_eq!(verdict(&[nobody().await, degraded]).await, partition);
        let degraded = answering(DEGRADED, witness_report("degraded", "down")).await;
        assert_eq!(verdict(&[degraded]).await, Verdict::Confirmed);

        // Any HTTP answer proves this node is not the one cut off.
        let other = answering("404 Not Found", "nothing here".to_owned()).await;
        assert_eq!(verdict(&[other]).await, Verdict::Confirmed);
        assert_eq!(
            verdict(&[nobody().await, nobody().await]).await,
            Verdict::Isolated
        );
        assert_eq!(verdict(&[nobody().await, down]).await, Verdict::Confirmed);
    }

    /// An external receiver used to be asked for a `/healthz` it does not
    /// have: with it for only "witness", no peer down was ever announced.
    #[tokio::test]
    async fn an_external_receiver_is_no_witness() {
        let mut config = quorum_config("http://127.0.0.1:1/", &[nobody().await]);
        let receiver = &mut config.peers[1];
        receiver.ping_url = receiver.witness_url.take();
        let client = crate::http::client(None).unwrap();
        assert_eq!(
            confirm_down(&client, &config, &config.peers[0]).await,
            Verdict::Confirmed
        );
    }

    /// A watch over `config`'s first peer, to be stepped by hand.
    async fn stepped(store: &Store, config: &Config) -> PeerWatch {
        let client = crate::http::client(None).unwrap();
        let peer = config.peers[0].clone();
        let saved = load_level(store, &peer).await;
        let mut state = AlertState::default();
        state.level = saved;
        let config_rx = watch::channel(Arc::new(config.clone())).1;
        PeerWatch {
            peer,
            connectivity: Connectivity::online(config_rx.clone(), store.clone()),
            config: config_rx,
            store: store.clone(),
            client: client.clone(),
            notifier: crate::notifications::shared(config, &client),
            cadence: Cadence::Every(1),
            started: 0,
            expected_since: 0,
            state,
            isolated_since: None,
            alert_state: AlertCell::default(),
            saved,
        }
    }

    fn missed() -> crate::probe::Outcome {
        crate::probe::Outcome::down(
            crate::probe::FailureKind::MissingHeartbeat,
            "no heartbeat".to_owned(),
        )
    }

    /// Isolation holds the alert back for a while, then lets it out with a
    /// note: with every witness dead, nobody else will ever tell.
    #[tokio::test]
    async fn isolation_delays_an_alert_and_does_not_swallow_it() {
        let (hook, posts) = crate::testing::webhook_sink().await;
        let store = Store::in_memory().await;
        let mut watch = stepped(&store, &watching_config(&hook)).await;
        watch.announce(&missed(), Verdict::Isolated, 1_000).await;
        let last = 1_000 + ISOLATION_MAX_SECS - 1;
        watch.announce(&missed(), Verdict::Isolated, last).await;
        assert_eq!(crate::testing::events(&posts), Vec::<String>::new());
        watch.announce(&missed(), Verdict::Isolated, last + 1).await;
        assert_eq!(crate::testing::events(&posts), ["down"]);
        let note = posts.lock().unwrap()[0]["vantage"].to_string();
        assert!(note.contains("this node may be the one cut off"), "{note}");
        assert_eq!(watch.state.level, AlertLevel::Down);
    }

    /// The witness comes and goes: one partition, one alert - and its
    /// recovery, even when the peer comes back while nobody answers.
    #[tokio::test]
    async fn a_partition_seen_through_isolation_is_announced_once_and_recovers() {
        let (hook, posts) = crate::testing::webhook_sink().await;
        let store = Store::in_memory().await;
        let mut watch = stepped(&store, &watching_config(&hook)).await;
        let partition = || Verdict::Partition("W".to_owned());
        for (at, verdict) in [
            (1_000, partition()),
            (1_060, Verdict::Isolated),
            (1_120, partition()),
            (1_180, Verdict::Isolated),
        ] {
            watch.announce(&missed(), verdict, at).await;
        }
        assert_eq!(crate::testing::events(&posts), ["peer_link_degraded"]);
        heartbeat(&store).await;
        watch.tick().await;
        assert_eq!(
            crate::testing::events(&posts),
            ["peer_link_degraded", "recovered"]
        );
    }

    async fn heartbeat(store: &Store) {
        db::insert_push(
            store,
            "frank-in",
            crate::status::CheckStatus::Up,
            None,
            None,
        )
        .await
        .unwrap();
    }

    /// What no channel took was not announced: it is sent again, down and
    /// recovery alike.
    #[tokio::test]
    async fn an_alert_no_channel_took_is_sent_again() {
        let refusing = watching_config(&crate::testing::webhook_refusing().await);
        let (hook, posts) = crate::testing::webhook_sink().await;
        let client = crate::http::client(None).unwrap();
        let working = crate::notifications::shared(&watching_config(&hook), &client);
        let store = Store::in_memory().await;

        let mut watch = stepped(&store, &refusing).await;
        let broken = watch.notifier.clone();
        watch.tick().await;
        assert_eq!(watch.state.level, AlertLevel::Healthy);
        watch.notifier = working.clone();
        watch.tick().await;
        watch.tick().await;
        assert_eq!(crate::testing::events(&posts), ["down"]);

        heartbeat(&store).await;
        watch.notifier = broken;
        watch.tick().await;
        watch.notifier = working;
        watch.tick().await;
        watch.tick().await;
        assert_eq!(crate::testing::events(&posts), ["down", "recovered"]);
    }

    /// The docs' promise: a restart neither repeats a peer's down nor loses
    /// its recovery.
    #[tokio::test]
    async fn the_level_announced_survives_a_restart() {
        let (hook, posts) = crate::testing::webhook_sink().await;
        let config = watching_config(&hook);
        let store = Store::in_memory().await;
        let mut watch = stepped(&store, &config).await;
        watch.tick().await;
        watch.save_level().await;
        assert_eq!(crate::testing::events(&posts), ["down"]);

        let mut watch = stepped(&store, &config).await;
        watch.tick().await;
        assert_eq!(crate::testing::events(&posts), ["down"]);
        heartbeat(&store).await;
        watch.tick().await;
        watch.save_level().await;
        assert_eq!(crate::testing::events(&posts), ["down", "recovered"]);
        assert_eq!(
            load_level(&store, &config.peers[0]).await,
            AlertLevel::Healthy
        );
    }

    /// The counters move only when something is sent: a repaired channel is
    /// noticed by the message that gets through.
    #[tokio::test]
    async fn a_retest_lets_the_heartbeat_resume_once_a_channel_is_repaired() {
        let (hook, posts) = crate::testing::webhook_sink().await;
        let client = crate::http::client(None).unwrap();
        let threshold = 3;
        let after_retest = async |url: &str| {
            let notifier = crate::notifications::shared(&watching_config(url), &client);
            let failing = hora_notify::ChannelHealth {
                consecutive_failures: threshold,
                ..hora_notify::ChannelHealth::default()
            };
            let health = notifier.load().health();
            health.lock().unwrap().insert("hook".to_owned(), failing);
            assert!(!alerts_can_leave(
                &notifier.load().health_snapshot(),
                threshold
            ));
            retest_channels(&notifier).await;
            alerts_can_leave(&notifier.load().health_snapshot(), threshold)
        };
        assert!(!after_retest(&crate::testing::webhook_refusing().await).await);
        assert!(after_retest(&hook).await);
        assert_eq!(crate::testing::events(&posts), ["alert"]);
    }
}
