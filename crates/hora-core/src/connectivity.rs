//! Whether it is this host that has no network, rather than every target at
//! once that is down.
//!
//! A host cut off fails every check it makes: each would be recorded as an
//! outage of its target, weigh on its uptime and be alerted once the network
//! is back. So a check that failed for lack of an answer first asks a few
//! reference addresses (`[connectivity] targets`). If not one of them answers,
//! this host is offline and the check says nothing about its target: it is
//! skipped, neither recorded nor counted, like one this host had no
//! descriptors for (see `probe::local`).
//!
//! Skipping a check can hide a real outage, so the excuse is narrow:
//!
//! - The references must have answered once (remembered across restarts). A
//!   node that is not let out to the internet never hears from them, and goes
//!   on as if this module did not exist.
//! - A target on the internet that answers contradicts silent references (a
//!   firewall that started to block them): they are not believed again until
//!   they answer.
//! - A target on an internal address does not need the internet. It is excused
//!   only when this host has no route to it either (the cable is out).
//! - An answer, however wrong - an HTTP error, a missing keyword - is an
//!   answer: those failures never get here.
//!
//! A reference is only connected to, and the connection closed: nothing is
//! sent. That happens once at start, after a failed check, and while offline.

use std::net::IpAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures_util::StreamExt as _;
use futures_util::future::BoxFuture;
use futures_util::stream::FuturesUnordered;
use hora_notify::{AlertSeverity, Event};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tracing::{error, info, warn};

use crate::alert_once;
use crate::config::{Config, Monitor, MonitorKind, SELF_MONITOR_ID, split_host_port};
use crate::db::{self, Store};
use crate::http::{Reach, reach};
use crate::notifications::Notifiers;
use crate::probe::FailureKind;

/// How long the references get to answer, all asked at once.
const ANSWER_WITHIN: Duration = Duration::from_secs(3);
/// How long "a reference answers" is taken as still true. Short: a check that
/// fails just after the network went must not be judged on the moment before.
const ONLINE_FRESH: Duration = Duration::from_secs(1);
/// The same for "none answers": the whole fleet fails at once then.
const OFFLINE_FRESH: Duration = Duration::from_secs(5);
/// How often an offline host looks whether it still is.
const RECHECK: Duration = Duration::from_secs(10);
/// How often references that never answered are given another chance.
const REARM_EVERY: Duration = Duration::from_hours(1);
/// How long a name may take to resolve, to tell where a target is.
const RESOLVE_WITHIN: Duration = Duration::from_secs(2);
/// An offline spell shorter than this is only logged.
pub(crate) const TOLD_FROM_SECS: i64 = 60;
/// How often, and for how long, the message about a spell is tried again.
const TELL_AGAIN: Duration = Duration::from_mins(1);
const TELL_FOR_SECS: i64 = crate::SECONDS_PER_DAY;
/// How many spells one message can cover.
const MAX_SPELLS: usize = 20;
/// The `meta` key holding the references that answered.
const REACHED_KEY: &str = "connectivity_reached";

/// Asks the references; `true` when one answers. A parameter so the tests need
/// no network.
type Ask = Box<dyn Fn(Vec<String>) -> BoxFuture<'static, bool> + Send + Sync>;

/// A stretch of time without network. In both clocks: the monotonic one to
/// compare with a check, the wall one to tell.
#[derive(Debug, Clone, Copy)]
struct Spell {
    since: i64,
    started: Instant,
    /// This host had no route to its own network either.
    unplugged: bool,
}

#[derive(Debug, Clone, Copy)]
struct Ended {
    spell: Spell,
    until: i64,
    /// The same moment, monotonic.
    at: Instant,
}

#[derive(Default)]
struct State {
    /// The references that have answered: only these are believed when silent.
    trusted: Option<Vec<String>>,
    /// Whether `trusted` was read from the database yet.
    loaded: bool,
    /// When the references were last asked.
    asked: Option<Instant>,
    offline: Option<Spell>,
    /// The last spell that ended.
    last: Option<Ended>,
    /// The spells nobody was told about yet, as (from, to).
    untold: Vec<(i64, i64)>,
}

/// This host's view of its own network, shared by everything that judges a
/// silence (see the module docs).
pub struct Connectivity {
    config: watch::Receiver<Arc<Config>>,
    store: Store,
    ask: Ask,
    /// One round of questions at a time; the others wait for its answer.
    round: tokio::sync::Mutex<()>,
    state: Mutex<State>,
    /// Moves when a spell begins or ends.
    flips: watch::Sender<u64>,
}

impl std::fmt::Debug for Connectivity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connectivity").finish_non_exhaustive()
    }
}

impl Connectivity {
    #[must_use]
    pub fn new(config: watch::Receiver<Arc<Config>>, store: Store) -> Arc<Self> {
        Self::with(
            config,
            store,
            Box::new(|targets| Box::pin(any_answers(targets))),
        )
    }

    /// One whose references always answer, for the tests of everything else:
    /// they must not depend on a network, nor reach out to one.
    #[cfg(test)]
    pub(crate) fn online(config: watch::Receiver<Arc<Config>>, store: Store) -> Arc<Self> {
        Self::with(
            config,
            store,
            Box::new(|_| Box::pin(std::future::ready(true))),
        )
    }

    fn with(config: watch::Receiver<Arc<Config>>, store: Store, ask: Ask) -> Arc<Self> {
        Arc::new(Self {
            config,
            store,
            ask,
            round: tokio::sync::Mutex::default(),
            state: Mutex::default(),
            flips: watch::Sender::new(0),
        })
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The references, or `None` when the whole thing is off.
    fn targets(&self) -> Option<Vec<String>> {
        let config = self.config.borrow();
        config
            .connectivity
            .check
            .then(|| config.connectivity.targets.clone())
    }

    /// Hears of every spell as it begins and as it ends.
    pub(crate) fn flips(&self) -> watch::Receiver<u64> {
        self.flips.subscribe()
    }

    /// Since when this host has been offline (unix seconds), as last found.
    #[must_use]
    pub fn offline_since(&self) -> Option<i64> {
        self.state().offline.map(|spell| spell.since)
    }

    /// Whether this host was offline at any time from `since` (unix seconds)
    /// to now.
    pub(crate) fn offline_after(&self, since: i64) -> bool {
        let state = self.state();
        state.offline.is_some() || state.last.is_some_and(|last| last.until >= since)
    }

    /// Whether this host is offline, asking the references unless they were
    /// asked a moment ago.
    async fn is_offline(&self) -> bool {
        let Some(targets) = self.targets() else {
            let mut state = self.state();
            state.offline = None;
            state.last = None;
            return false;
        };
        let _round = self.round.lock().await;
        self.load().await;
        {
            let state = self.state();
            let fresh = if state.offline.is_some() {
                OFFLINE_FRESH
            } else {
                ONLINE_FRESH
            };
            if state.asked.is_some_and(|at| at.elapsed() < fresh) {
                return state.offline.is_some();
            }
        }
        self.ask_now(targets).await
    }

    /// Ask, whatever was found before. The caller holds `round`.
    async fn ask_now(&self, targets: Vec<String>) -> bool {
        let mut answered = (self.ask)(targets.clone()).await;
        let new_ones = answered;
        // The list was changed during a spell. The new references may be wrong,
        // so their silence ends nothing: the ones it began on are asked too.
        let before = {
            let state = self.state();
            state
                .trusted
                .clone()
                .filter(|before| state.offline.is_some() && *before != targets)
        };
        if !answered && let Some(before) = before {
            answered = (self.ask)(before).await;
        }
        let now = jiff::Timestamp::now().as_second();
        let newly_trusted = {
            let mut state = self.state();
            state.asked = Some(Instant::now());
            let trusted = state.trusted.as_ref() == Some(&targets);
            if !answered {
                if !trusted && state.offline.is_none() {
                    // Another list than the one that was believed.
                    return false;
                }
                if state.offline.is_none() {
                    state.offline = Some(Spell {
                        since: now,
                        started: Instant::now(),
                        unplugged: false,
                    });
                    error!(
                        "this host is offline: none of {} answers. Checks of what is on the \
                         internet are skipped, not counted as failures, until one does",
                        targets.join(", ")
                    );
                    self.flips.send_modify(|flips| *flips += 1);
                }
                return true;
            }
            if let Some(spell) = state.offline.take() {
                state.last = Some(Ended {
                    spell,
                    until: now,
                    at: Instant::now(),
                });
                let lasted = now.saturating_sub(spell.since);
                info!(
                    "this host is online again, after {}",
                    crate::fmt::duration(lasted)
                );
                if lasted >= TOLD_FROM_SECS {
                    if state.untold.len() == MAX_SPELLS {
                        state.untold.remove(0);
                    }
                    state.untold.push((spell.since, now));
                }
                self.flips.send_modify(|flips| *flips += 1);
            }
            let newly_trusted = new_ones && !trusted;
            if newly_trusted {
                state.trusted = Some(targets.clone());
            }
            newly_trusted
        };
        if newly_trusted {
            let saved = db::meta_set(&self.store, REACHED_KEY, &targets.join(" ")).await;
            if let Err(err) = saved {
                warn!("cannot remember that the references answered: {err:#}");
            }
        }
        false
    }

    /// Read which references answered a previous run, once: a host that boots
    /// without network must know it is the one that is offline.
    async fn load(&self) {
        if self.state().loaded {
            return;
        }
        match db::meta_get(&self.store, REACHED_KEY).await {
            Ok(reached) => {
                let mut state = self.state();
                state.loaded = true;
                state.trusted =
                    reached.map(|targets| targets.split_whitespace().map(str::to_owned).collect());
            }
            Err(err) => warn!("cannot read whether the references ever answered: {err:#}"),
        }
    }

    /// Whether silent references would mean anything: these have answered once,
    /// or a spell is on. If not, asking them only makes a failed check wait -
    /// for three seconds, each time, on a node kept off the internet.
    async fn believes(&self, targets: &[String]) -> bool {
        self.load().await;
        let state = self.state();
        state.offline.is_some() || state.trusted.as_deref() == Some(targets)
    }

    /// Whether the failure `reason` of a check of `monitor` begun at `began`
    /// is this host being offline, and so no verdict on the target. Also when
    /// the network came back while the check was waiting.
    pub async fn excuses(
        &self,
        monitor: &Monitor,
        reason: Option<FailureKind>,
        began: Instant,
    ) -> bool {
        if !reason.is_some_and(no_answer) {
            return false;
        }
        let Some(targets) = self.targets() else {
            return false;
        };
        let offline = self.believes(&targets).await && self.is_offline().await;
        let overlapped = {
            let state = self.state();
            // An MQTT check reads a connection that takes a moment to come back.
            let settling = if matches!(monitor.spec, MonitorKind::Mqtt(_)) {
                RECONNECT
            } else {
                Duration::ZERO
            };
            state.last.filter(|last| last.at + settling >= began)
        };
        if !offline && overlapped.is_none() {
            return false;
        }
        let place = if matches!(reason, Some(FailureKind::Unresolvable)) {
            Reach::Unknown
        } else {
            self.place(monitor).await
        };
        match place {
            Reach::Public | Reach::Unknown => true,
            Reach::Internal(ip) if offline && no_route(ip) => {
                if let Some(spell) = &mut self.state().offline {
                    spell.unplugged = true;
                }
                true
            }
            Reach::Internal(_) => overlapped.is_some_and(|last| last.spell.unplugged),
        }
    }

    /// A check of `monitor` begun at `began` got its answer. What it says of
    /// the network: silent references are wrong if it came from the internet,
    /// and ones that never answered may do so now.
    pub(crate) async fn reached(self: &Arc<Self>, monitor: &Monitor, began: Instant) {
        // Answers that may come from nearer than the target: a resolver's or
        // a proxy's cache, a message received earlier.
        let direct = matches!(
            monitor.spec,
            MonitorKind::Http(_) | MonitorKind::Tcp(_) | MonitorKind::Icmp(_)
        ) && monitor.proxy().is_none();
        if !direct {
            return;
        }
        let Some(targets) = self.targets() else {
            return;
        };
        let contradicted = {
            let state = self.state();
            if let Some(spell) = state.offline {
                began >= spell.started
            } else {
                let due = state.asked.is_none_or(|at| at.elapsed() >= REARM_EVERY);
                if due && state.trusted.as_ref() != Some(&targets) {
                    // Not awaited: this monitor has its next check to run.
                    let this = Arc::clone(self);
                    tokio::spawn(async move { this.is_offline().await });
                }
                false
            }
        };
        if !contradicted || self.place(monitor).await != Reach::Public {
            return;
        }
        let _round = self.round.lock().await;
        // Asked anew: the network may simply be back.
        if self.offline_since().is_none() || !self.ask_now(targets.clone()).await {
            return;
        }
        warn!(
            monitor = %monitor.id,
            "not offline after all: this monitor's target answers, but none of {}. They are not \
             relied on until they answer again: allow them through the firewall, or set \
             [connectivity] targets to addresses this host can reach",
            targets.join(", ")
        );
        {
            let mut state = self.state();
            state.offline = None;
            state.last = None;
            state.trusted = None;
        }
        self.flips.send_modify(|flips| *flips += 1);
        if let Err(err) = db::meta_delete(&self.store, REACHED_KEY).await {
            warn!("cannot forget that the references answered: {err:#}");
        }
    }

    /// Until when (unix seconds) a heartbeat that became late at `late_at` is
    /// not called missed: it could not come in while this host was offline,
    /// and gets `grace` seconds once it is back. `None`: it is missed. So is one
    /// whose `last` heartbeat came in during the spell: its job does not need
    /// the internet to reach this host (or the references are wrong).
    pub(crate) async fn hold(
        &self,
        last: Option<i64>,
        late_at: i64,
        grace: i64,
        now: i64,
    ) -> Option<i64> {
        self.targets()?;
        // Asked while it can matter; a job dead for days is no reason to.
        if now.saturating_sub(late_at) <= grace.max(NOTICED_WITHIN_SECS) {
            self.is_offline().await;
        }
        let state = self.state();
        let during = |spell: Spell| {
            late_at.saturating_add(NOTICED_WITHIN_SECS) >= spell.since
                && last.is_none_or(|last| last <= spell.since)
        };
        if let Some(spell) = state.offline {
            // Looked at again soon: the grace runs from the return, not from here.
            return during(spell).then(|| now.saturating_add(grace.clamp(1, 60)));
        }
        let last = state.last?;
        let until = last.until.saturating_add(grace);
        (during(last.spell) && now <= until).then_some(until)
    }

    async fn place(&self, monitor: &Monitor) -> Reach {
        let host = match &monitor.spec {
            MonitorKind::Http(_) => url_host(monitor.target()),
            MonitorKind::Tcp(_) => {
                split_host_port(monitor.target()).map(|(host, _)| host.to_owned())
            }
            MonitorKind::Icmp(_) => Some(monitor.target().to_owned()),
            MonitorKind::Mqtt(spec) => {
                let config = self.config.borrow();
                config
                    .brokers
                    .iter()
                    .find(|broker| broker.name == spec.broker)
                    .and_then(|broker| url_host(broker.url.as_ref()))
            }
            // A lookup leans on the internet, wherever the resolver is.
            MonitorKind::Dns(_) => return Reach::Public,
            // Not checks of a target Hora knows.
            MonitorKind::Push(_) | MonitorKind::Exec(_) => None,
        };
        match host {
            Some(host) => tokio::time::timeout(RESOLVE_WITHIN, reach(&host))
                .await
                .unwrap_or(Reach::Unknown),
            None => Reach::Unknown,
        }
    }

    /// Tell what was missed, once somebody can hear it. `true` when there is
    /// nothing left to tell.
    async fn tell(&self, notifier: &Notifiers) -> bool {
        let now = jiff::Timestamp::now().as_second();
        let untold = {
            let mut state = self.state();
            state
                .untold
                .retain(|(_, until)| now.saturating_sub(*until) < TELL_FOR_SECS);
            state.untold.clone()
        };
        if untold.is_empty() {
            return true;
        }
        let snapshot = self.config.borrow().clone();
        let muted = crate::scheduler::muted_under(&self.store, &snapshot, SELF_MONITOR_ID).await;
        let routes = snapshot
            .find_monitor(SELF_MONITOR_ID)
            .and_then(|monitor| monitor.notify.clone());
        let message = spells(&untold);
        let event = Event::Alert {
            monitor: "hora",
            severity: AlertSeverity::Info,
            title: "this node was offline",
            message: &message,
        };
        let told = muted
            || alert_once::dispatch(notifier, event, routes.as_deref(), SELF_MONITOR_ID).await;
        if told {
            // The ones added meanwhile stay.
            self.state().untold.retain(|spell| !untold.contains(spell));
        }
        told
    }
}

/// How long after a heartbeat is late its monitor may take to look, and so to
/// find this host offline: a spell noticed within this of the deadline is what
/// kept the heartbeat out.
const NOTICED_WITHIN_SECS: i64 = 120;
/// How long the MQTT connections get to come back once the network has.
const RECONNECT: Duration = Duration::from_mins(1);

/// "No network from ... to ... (35 min). ..."
fn spells(untold: &[(i64, i64)]) -> String {
    let list: Vec<String> = untold
        .iter()
        .map(|&(since, until)| {
            format!(
                "from {} to {} ({})",
                crate::fmt::instant(since),
                crate::fmt::instant(until),
                crate::fmt::duration(until.saturating_sub(since))
            )
        })
        .collect();
    format!(
        "No network {}. Checks of what is on the internet were skipped meanwhile, not counted as \
         failures.",
        list.join(", ")
    )
}

/// Whether a failure is the lack of an answer, which this host being offline
/// explains. Every kind is named: a new one has to choose.
fn no_answer(reason: FailureKind) -> bool {
    match reason {
        FailureKind::Timeout
        | FailureKind::ConnectionFailed
        | FailureKind::ConnectionTimedOut
        | FailureKind::RequestError
        | FailureKind::InvalidBody
        | FailureKind::Unresolvable
        | FailureKind::DnsFailed
        | FailureKind::DnsTimeout
        | FailureKind::Ping
        | FailureKind::BothFamiliesFailing
        | FailureKind::NoMessage
        | FailureKind::Other => true,
        // An answer, or a heartbeat (see `hold`), or none of the network's
        // business. One address family of two still works for the last pair.
        FailureKind::TooManyRedirects
        | FailureKind::InsecureRedirect
        | FailureKind::PrivateRedirect
        | FailureKind::UnverifiedRedirect
        | FailureKind::Http
        | FailureKind::Content
        | FailureKind::DnsMismatch
        | FailureKind::NoRecords
        | FailureKind::Plugin
        | FailureKind::MissingHeartbeat
        | FailureKind::MissedSchedule
        | FailureKind::NoHeartbeatYet
        | FailureKind::Pushed
        | FailureKind::Local
        | FailureKind::Ipv4Failing
        | FailureKind::Ipv6Failing => false,
    }
}

fn url_host(url: &str) -> Option<String> {
    reqwest::Url::parse(url).ok()?.host_str().map(str::to_owned)
}

/// Whether this host has no way to `ip` at all: no interface up on its
/// network, no route. Asked of the kernel by connecting a UDP socket, which
/// sends nothing.
fn no_route(ip: IpAddr) -> bool {
    use std::io::ErrorKind;
    let any: IpAddr = if ip.is_ipv4() {
        std::net::Ipv4Addr::UNSPECIFIED.into()
    } else {
        std::net::Ipv6Addr::UNSPECIFIED.into()
    };
    let Ok(socket) = std::net::UdpSocket::bind((any, 0)) else {
        return false;
    };
    socket.connect((ip, 9)).is_err_and(|err| {
        matches!(
            err.kind(),
            ErrorKind::NetworkUnreachable
                | ErrorKind::HostUnreachable
                | ErrorKind::NetworkDown
                | ErrorKind::AddrNotAvailable
        )
    })
}

/// Whether any of `targets` answers a TCP connection. A refusal is an answer:
/// something out there sent it.
async fn any_answers(targets: Vec<String>) -> bool {
    let mut attempts: FuturesUnordered<_> = targets
        .iter()
        .filter_map(|target| split_host_port(target))
        .map(|(host, port)| async move {
            match crate::connect::connect(host, port, ANSWER_WITHIN).await {
                Ok(_connection) => true,
                Err(err) => err.kind() == std::io::ErrorKind::ConnectionRefused,
            }
        })
        .collect();
    while let Some(answered) = attempts.next().await {
        if answered {
            return true;
        }
    }
    false
}

/// Follow this host's network until `shutdown`: ask the references once at
/// start (and when they change), notice the return of the network without
/// waiting for a check, and tell about the spells that ended.
#[must_use]
pub fn spawn(
    connectivity: Arc<Connectivity>,
    notifier: Notifiers,
    mut shutdown: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut config = connectivity.config.clone();
        let mut targets = connectivity.targets();
        let mut flips = connectivity.flips();
        let mut reloads = true;
        connectivity.is_offline().await;
        loop {
            let offline = connectivity.offline_since().is_some();
            let told = offline || connectivity.tell(&notifier).await;
            let pause = if offline { RECHECK } else { TELL_AGAIN };
            tokio::select! {
                () = tokio::time::sleep(pause), if offline || !told => {
                    if offline {
                        connectivity.is_offline().await;
                    }
                }
                _ = flips.changed() => {}
                changed = config.changed(), if reloads => {
                    reloads = changed.is_ok();
                    let now = connectivity.targets();
                    if now != targets {
                        targets = now;
                        connectivity.is_offline().await;
                    }
                }
                _ = shutdown.changed() => break,
            }
        }
    })
}

#[cfg(test)]
mod tests;
