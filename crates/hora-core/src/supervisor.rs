//! Supervises monitor tasks and hot-reloads the configuration.
//!
//! The live config is shared through a [`watch`] channel every component reads.
//! On SIGHUP or a change to the config file (how one is noticed is
//! [`config_watch`]'s business), the file is re-read and the running
//! monitor tasks are reconciled: new monitors start, removed ones stop, changed
//! ones restart - unchanged monitors keep running, so a reload never interrupts
//! existing checks. Each monitor's (and peer's) alert state lives here, outside
//! its task, so a restarted task neither re-announces an outage nor loses its
//! recovery; a task that stopped on its own is noticed, logged and restarted.
//!
//! That last net does not catch a panic in a release build: the release
//! profile is `panic = "abort"` (binary size), so a panic anywhere ends the
//! whole process, and it is the container runtime or the service manager
//! (`restart: unless-stopped`, `Restart=on-failure`) that brings Hora back. The
//! in-memory alert state is lost with the process; what the next start
//! rebuilds it from is in the database: an open incident says the monitor was
//! down (so its down is not announced twice and its recovery is), and
//! `incidents.notified` says whether that down alert had gone out (if not, the
//! start confirms and announces it). Only a debug build, which unwinds, sees a
//! panicked task here.
//!
//! Read once at startup, so that changing them still requires a restart:
//! `server.bind`, `database_path`, `database`, `max_connections`,
//! `max_connections_per_ip`, `allowed_origins`, `client_ip_header`,
//! `trusted_proxies`, `rate_limit_refill_secs` and `rate_limit_burst` (and the
//! environment: `HORA_EXEC_DIR` and the `${VAR}` values).
//! Everything else - monitors, peers (the surveillance mesh), notification
//! channels, intervals, thresholds, retention, the certificate window - reloads
//! live: peer-watch tasks are reconciled like monitors, and the outbound
//! heartbeat reads `[health]` on every cycle.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use crate::db::Store;
use reqwest::Client;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tracing::{error, info, warn};

use crate::coalesce::{self, AlertMsg};
use crate::config::{self, Config, Monitor, Peer};
use crate::config_watch;
use crate::connectivity::Connectivity;
use crate::mesh::peer::spawn_watch;
use crate::notifications::{self, Notifiers};
use crate::scheduler::{self, AlertCell};
use crate::self_check::SelfHealth;

/// A running task and the spec (monitor or peer) it was spawned for.
struct Running<T> {
    spec: T,
    task: JoinHandle<()>,
}

/// The tasks of one kind (monitors or peer watches), with the alert state of
/// each id. The state outlives the tasks: it is dropped only when the id leaves
/// the configuration.
struct Fleet<T> {
    running: HashMap<String, Running<T>>,
    alert_states: HashMap<String, AlertCell>,
}

impl<T> Default for Fleet<T> {
    fn default() -> Self {
        Self {
            running: HashMap::new(),
            alert_states: HashMap::new(),
        }
    }
}

impl<T: PartialEq> Fleet<T> {
    /// Stop the tasks whose id left `desired` or whose spec changed, and drop
    /// the alert state of the ids that left. Waits for them to be gone: an
    /// abort takes effect at the task's next `.await`, and one confirming a
    /// down meanwhile would alert beside the task that replaces it.
    async fn retire(&mut self, desired: &HashMap<&str, &T>) {
        let retired: Vec<JoinHandle<()>> = self
            .running
            .extract_if(|id, run| {
                desired
                    .get(id.as_str())
                    .is_none_or(|spec| **spec != run.spec)
            })
            .map(|(_, run)| run.task)
            .collect();
        for task in &retired {
            task.abort();
        }
        // Bounded: a task busy without an `.await` must not hold the reload.
        let gone = futures_util::future::join_all(retired);
        if tokio::time::timeout(RETIRE_WAIT, gone).await.is_err() {
            warn!("some replaced tasks are still finishing their last step");
        }
        self.alert_states
            .retain(|id, _| desired.contains_key(id.as_str()));
    }

    /// The alert state for `id`, created empty on first use.
    fn alert_state(&mut self, id: &str) -> AlertCell {
        self.alert_states.entry(id.to_owned()).or_default().clone()
    }

    /// Remove (and log) every task that finished on its own, so the next
    /// reconcile restarts it with its alert state. Returns whether any was
    /// found. Before shutdown a task has no reason to return, so this is a net
    /// for a loop that ended by mistake; a panic reaches it only in a build
    /// that unwinds (debug, tests) - in a release build it has already aborted
    /// the process (see the module docs).
    async fn reap_dead(&mut self, what: &str, health: &SelfHealth) -> bool {
        let dead: Vec<String> = self
            .running
            .iter()
            .filter(|(_, run)| run.task.is_finished())
            .map(|(id, _)| id.clone())
            .collect();
        for id in &dead {
            if let Some(run) = self.running.remove(id) {
                // A JoinError's Display carries the panic message (builds
                // that unwind only).
                let cause = run
                    .task
                    .await
                    .err()
                    .map_or_else(|| "it returned".to_owned(), |err| err.to_string());
                error!(id = %id, "{what} task stopped unexpectedly ({cause}); restarting it");
                health.task_died(what, id, jiff::Timestamp::now().as_second());
            }
        }
        !dead.is_empty()
    }

    /// Await every task (they observe the shutdown signal themselves).
    async fn drain(&mut self) {
        for (_, run) in self.running.drain() {
            let _ = run.task.await;
        }
    }
}

/// How long a reload waits for the tasks it replaces to be gone.
const RETIRE_WAIT: Duration = Duration::from_secs(5);

/// How often the supervisor checks for tasks that stopped on their own, which
/// nothing else would notice: a monitor would silently stop being checked.
/// (A panic is not one of them in a release build: it aborts the process.)
const LIVENESS_CHECK: Duration = Duration::from_secs(30);

/// The shared handles threaded from [`start`] through the reload loop into each
/// spawned monitor: the database pool, the mesh client, the notifier client
/// (used to rebuild channels on reload), the hot-swappable notifier set, and the scheduler
/// liveness beacon.
struct Deps {
    store: Store,
    /// The shared MQTT connections, one per used broker.
    mqtt: Arc<crate::mqtt::MqttHub>,
    client: Client,
    /// The channels' own (see [`notify_client`](crate::http::notify_client)).
    notify_client: Client,
    /// The monitors' probe clients, one per proxy (see [`ProbeClients`]).
    probe_clients: Mutex<ProbeClients>,
    notifier: Notifiers,
    /// Inbox of the alert coalescer (root-cause grouping); every monitor loop
    /// gets a clone.
    alerts: mpsc::UnboundedSender<AlertMsg>,
    last_tick: Arc<AtomicU64>,
    /// Whether this host is the one that is offline.
    connectivity: Arc<Connectivity>,
    /// Reaped tasks and a dead coalescer, for the self-check and the heartbeat.
    self_health: Arc<SelfHealth>,
}

/// A handle to the running supervisor: the live config and the hot-swappable
/// notifier set, both shared with the rest of the application.
pub struct Handle {
    pub config: watch::Receiver<Arc<Config>>,
    pub notifier: Notifiers,
    /// This host's view of its own network.
    pub connectivity: Arc<Connectivity>,
    /// Reaped tasks and a dead coalescer, for the self-check and the heartbeat.
    pub self_health: Arc<SelfHealth>,
    /// The supervise task; await it on shutdown to drain the monitor tasks.
    pub task: JoinHandle<()>,
}

/// Start supervising: build the notifier set, spawn the initial monitors and the
/// reload loop, and return the handles every component reads. `config_text` is
/// the text `initial` was loaded from: the file is compared with it, so an edit
/// made since is a reload.
#[must_use]
pub fn start(
    initial: Config,
    config_path: PathBuf,
    config_text: String,
    store: Store,
    client: Client,
    last_tick: Arc<AtomicU64>,
    shutdown: watch::Receiver<bool>,
) -> Handle {
    // No option of its own can make it fail where `client` was built; better
    // a channel that follows one redirect too many than no channel.
    let notify_client = crate::http::notify_client().unwrap_or_else(|err| {
        error!("cannot build the notification client, using the shared one: {err:#}");
        client.clone()
    });
    let notifier = notifications::shared(&initial, &notify_client);
    crate::clock::set_zone(initial.server.zone());
    let (tx, rx) = watch::channel(Arc::new(initial));
    let (alerts_tx, alerts_rx) = mpsc::unbounded_channel();
    let coalescer = coalesce::spawn(
        rx.clone(),
        Arc::clone(&notifier),
        store.clone(),
        alerts_rx,
        shutdown.clone(),
    );
    let (mqtt, mqtt_task) = crate::mqtt::spawn(rx.clone(), shutdown.clone());
    let connectivity = Connectivity::new(rx.clone(), store.clone());
    let deps = Deps {
        store,
        mqtt,
        client,
        notify_client,
        probe_clients: Mutex::default(),
        notifier: Arc::clone(&notifier),
        alerts: alerts_tx,
        last_tick,
        connectivity: Arc::clone(&connectivity),
        self_health: Arc::default(),
    };
    let self_health = Arc::clone(&deps.self_health);
    let supervisor_rx = rx.clone();
    let task = tokio::spawn(async move {
        let file = (config_path, config_text);
        supervise(tx, supervisor_rx, file, deps, coalescer, shutdown).await;
        // The connections close on the same shutdown signal.
        let _ = mqtt_task.await;
    });
    Handle {
        config: rx,
        notifier,
        connectivity,
        self_health,
        task,
    }
}

async fn supervise(
    tx: watch::Sender<Arc<Config>>,
    rx: watch::Receiver<Arc<Config>>,
    (config_path, config_text): (PathBuf, String),
    deps: Deps,
    coalescer: JoinHandle<()>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut monitors: Fleet<Monitor> = Fleet::default();
    let mut peers: Fleet<Peer> = Fleet::default();
    reconcile(&mut monitors, &rx, &deps, &shutdown).await;
    reconcile_peers(&mut peers, &rx, &deps, &shutdown).await;

    // Everything that can ask for a reload, debounced and reduced to "the file
    // now holds a text that was not seen before"; dropped (and so stopped) when
    // this function returns.
    let mut reloads = config_watch::start(&config_path, config_text);
    let mut liveness = tokio::time::interval(LIVENESS_CHECK);
    liveness.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut coalescer_dead_logged = false;
    loop {
        let changed = tokio::select! {
            changed = reloads.next_change() => changed,
            _ = liveness.tick() => {
                // A task finishing because shutdown began is not a death.
                if *shutdown.borrow() {
                    break;
                }
                if monitors.reap_dead("monitor", &deps.self_health).await {
                    reconcile(&mut monitors, &rx, &deps, &shutdown).await;
                }
                if peers.reap_dead("peer watch", &deps.self_health).await {
                    reconcile_peers(&mut peers, &rx, &deps, &shutdown).await;
                }
                if coalescer.is_finished() && !coalescer_dead_logged {
                    coalescer_dead_logged = true;
                    deps.self_health.coalescer_died();
                    error!("the alert coalescer stopped: down and recovered alerts can no longer be delivered until Hora is restarted");
                }
                continue;
            }
            _ = shutdown.changed() => break,
        };
        let Some(raw) = changed else {
            break;
        };

        let Some(config) =
            apply_reload(&raw, &config_path, &tx, &deps.notifier, &deps.notify_client)
        else {
            continue;
        };
        log_issues(&config);
        reconcile(&mut monitors, &rx, &deps, &shutdown).await;
        reconcile_peers(&mut peers, &rx, &deps, &shutdown).await;
        info!(
            "configuration reloaded ({} monitors, {} peers, {} channels)",
            config.monitors.len(),
            config.peers.iter().filter(|peer| peer.is_watched()).count(),
            deps.notifier.load().len(),
        );
    }

    // On shutdown the monitor and peer-watch tasks observe the same signal and
    // break; await them, then close the coalescer's inbox (the last sender is
    // ours) so it handles every alert they sent on their way out, releases its
    // grouping window and empties the delivery lanes.
    monitors.drain().await;
    peers.drain().await;
    drop(deps);
    let _ = coalescer.await;
}

/// Parse the re-read config text leniently and put what loads in force: the
/// channels are rebuilt (so credential and channel changes apply live, with
/// the per-channel failure counters carried over so a channel that has been
/// failing survives the reload) and the new config is published. An entry
/// that does not validate is left out ([`config::parse_lenient`]) - never
/// kept in an older version - and the configuration monitor reports it.
/// A text with no partial form - a syntax error, invalid global settings -
/// changes no monitor and no channel: the node keeps watching and alerting
/// on the config it had, says so, and the configuration monitor is down
/// until a text loads (`None` is returned, nothing is to reconcile). What
/// the loader only warns about (a `${VAR}` that is not set, a channel it
/// leaves disabled) applies, with its warning.
fn apply_reload(
    raw: &str,
    config_path: &Path,
    tx: &watch::Sender<Arc<Config>>,
    notifier: &Notifiers,
    client: &Client,
) -> Option<Arc<Config>> {
    match config::parse_lenient_at(raw, config_path) {
        Ok(config) => {
            let config = Arc::new(config);
            let health = notifier.load().health();
            notifier.store(Arc::new(notifications::build(
                &config,
                client,
                Some(health),
            )));
            crate::clock::set_zone(config.server.zone());
            // The supervisor holds a receiver of its own, so nobody is ever
            // missing to hear this.
            tx.send_replace(Arc::clone(&config));
            Some(config)
        }
        Err(err) => {
            error!("config reload failed, monitors keep their previous configuration: {err:#}");
            tx.send_modify(|current| {
                let mut kept = Config::clone(current);
                kept.issues.retain(|issue| issue.item != RELOAD_ISSUE);
                // Not the error itself: it may quote what the file holds, and
                // this goes out as an alert and onto the page. The log line above has it.
                kept.issues.push(config::ConfigIssue::new(
                    RELOAD_ISSUE,
                    "cannot be loaded (the log says why); the monitors keep running the \
                     configuration loaded before",
                ));
                *current = Arc::new(kept);
            });
            None
        }
    }
}

/// The issue a config file that cannot be loaded at all stands under.
const RELOAD_ISSUE: &str = "config file";

/// One ERROR line per entry a lenient load left out or changed.
pub fn log_issues(config: &Config) {
    for issue in &config.issues {
        error!("config: {issue}");
    }
    if config.cannot_alert {
        error!(
            "config: no notification channel can send, or no monitor could be loaded - Hora cannot \
             alert by itself and withholds its external heartbeat"
        );
    }
}

/// Diff running tasks against the latest config: stop removed or changed
/// monitors, start new or changed ones, leave unchanged ones untouched. A
/// restarted monitor resumes its alert state (see [`AlertCell`]).
async fn reconcile(
    fleet: &mut Fleet<Monitor>,
    rx: &watch::Receiver<Arc<Config>>,
    deps: &Deps,
    shutdown: &watch::Receiver<bool>,
) {
    let config = rx.borrow().clone();

    let desired: HashMap<&str, &Monitor> =
        config.monitors.iter().map(|m| (m.id.as_str(), m)).collect();
    fleet.retire(&desired).await;

    let mut probe_clients = deps
        .probe_clients
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    probe_clients.retain_used(&config);
    for monitor in &config.monitors {
        if !fleet.running.contains_key(&monitor.id) {
            // The proxy URL is validated at config load, so this rarely fails.
            let client = match probe_clients.get(monitor) {
                Ok(client) => client,
                Err(err) => {
                    warn!(monitor = %monitor.id, "monitor not started, bad proxy: {err:#}");
                    continue;
                }
            };
            let task = scheduler::spawn_monitor(
                monitor.clone(),
                rx.clone(),
                scheduler::MonitorDeps {
                    store: deps.store.clone(),
                    mqtt: Arc::clone(&deps.mqtt),
                    client,
                    confirm_client: deps.client.clone(),
                    alerts: deps.alerts.clone(),
                    connectivity: Arc::clone(&deps.connectivity),
                    last_tick: Arc::clone(&deps.last_tick),
                    alert_state: fleet.alert_state(&monitor.id),
                    reannounce_secs: scheduler::REANNOUNCE_SECS,
                },
                shutdown.clone(),
            );
            fleet.running.insert(
                monitor.id.clone(),
                Running {
                    spec: monitor.clone(),
                    task,
                },
            );
        }
    }
}

/// The probe clients monitors share: one for every monitor without a proxy,
/// one per proxy URL for the others - and apart from those, the same again
/// for the monitors with `ignore_tls`, which never share a verifying client.
/// A timeout past the usual connection timeout takes a client of its own too.
/// A client carries its own TLS setup -
/// about 45 KB - so one per monitor cost 450 MB at 10,000 monitors. Nothing
/// about a probe client is per monitor (credentials and timeouts are set per
/// request), and it keeps no connection between probes
/// (see [`probe_client`](crate::http::probe_client)).
#[derive(Default)]
struct ProbeClients {
    clients: HashMap<ProbeClientKey, Client>,
}

/// What a probe client is built from: proxy, `ignore_tls` and the connection
/// timeout.
type ProbeClientKey = (Option<String>, bool, Duration);

fn probe_client_key(monitor: &Monitor) -> ProbeClientKey {
    (
        monitor.proxy().map(str::to_owned),
        monitor.ignore_tls(),
        crate::http::probe_connect_timeout(monitor.timeout()),
    )
}

impl ProbeClients {
    /// The client that probes `monitor`, built on first use.
    fn get(&mut self, monitor: &Monitor) -> reqwest::Result<Client> {
        let key = probe_client_key(monitor);
        if let Some(client) = self.clients.get(&key) {
            return Ok(client.clone());
        }
        let (proxy, ignore_tls, connect) = &key;
        let client = crate::http::probe_client_within(proxy.as_deref(), *ignore_tls, *connect)?;
        self.clients.insert(key, client.clone());
        Ok(client)
    }

    /// Forget the clients no monitor uses any more (running monitors keep
    /// their own handle on theirs until they restart).
    fn retain_used(&mut self, config: &Config) {
        let used: HashSet<ProbeClientKey> = config.monitors.iter().map(probe_client_key).collect();
        self.clients.retain(|key, _| used.contains(key));
    }
}

/// Diff running peer-watch tasks against the latest config: stop removed or
/// changed peers, start new or changed ones, leave unchanged ones running. Only
/// watched peers (those with `expect_every_secs`) get a task.
async fn reconcile_peers(
    fleet: &mut Fleet<Peer>,
    rx: &watch::Receiver<Arc<Config>>,
    deps: &Deps,
    shutdown: &watch::Receiver<bool>,
) {
    let config = rx.borrow().clone();

    let desired: HashMap<&str, &Peer> = config
        .peers
        .iter()
        .filter(|peer| peer.is_watched())
        .map(|peer| (peer.id.as_str(), peer))
        .collect();
    fleet.retire(&desired).await;

    for peer in config.peers.iter().filter(|peer| peer.is_watched()) {
        if !fleet.running.contains_key(&peer.id) {
            let task = spawn_watch(
                peer.clone(),
                rx.clone(),
                deps.store.clone(),
                deps.client.clone(),
                Arc::clone(&deps.notifier),
                fleet.alert_state(&peer.id),
                Arc::clone(&deps.connectivity),
                shutdown.clone(),
            );
            fleet.running.insert(
                peer.id.clone(),
                Running {
                    spec: peer.clone(),
                    task,
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What `reap_dead` is still for: a task that returned on its own.
    #[tokio::test]
    async fn a_task_that_returned_is_reaped_once() {
        let mut fleet: Fleet<u8> = Fleet::default();
        let task = tokio::spawn(async {});
        while !task.is_finished() {
            tokio::task::yield_now().await;
        }
        fleet
            .running
            .insert("api".to_owned(), Running { spec: 1, task });
        let health = SelfHealth::default();
        assert!(fleet.reap_dead("monitor", &health).await);
        assert!(fleet.running.is_empty());
        assert!(!fleet.reap_dead("monitor", &health).await);
        assert!(!health.cannot_deliver(), "a task is not the coalescer");
    }

    /// A replaced task is gone before the one that replaces it starts.
    #[tokio::test]
    async fn a_retired_task_is_gone_when_its_replacement_starts() {
        struct Gone(Arc<std::sync::atomic::AtomicBool>);
        impl Drop for Gone {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let gone = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut fleet: Fleet<u8> = Fleet::default();
        for (id, flag) in [("api", Some(Gone(Arc::clone(&gone)))), ("web", None)] {
            let task = tokio::spawn(async move {
                let _held = flag;
                std::future::pending::<()>().await;
            });
            fleet
                .running
                .insert(id.to_owned(), Running { spec: 1, task });
        }
        fleet
            .retire(&HashMap::from([("api", &2), ("web", &1)]))
            .await;
        assert!(gone.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(fleet.running.keys().collect::<Vec<_>>(), ["web"]);
    }

    /// The docs of this module, of `AlertCell` and of the status refresher say
    /// a panic aborts a release build. They are wrong the day this changes.
    #[test]
    fn the_release_profile_aborts_on_panic() {
        let manifest = include_str!("../../../Cargo.toml");
        let release = manifest
            .split("[profile.release]")
            .nth(1)
            .expect("a release profile");
        let release = release.split("\n[").next().unwrap_or(release);
        assert!(release.contains("panic = \"abort\""), "{release}");
    }

    const RELOAD_BEFORE: &str = "[page]\n[server]\n[[channels]]\nname = \"ops\"\n\
         type = \"discord\"\nwebhook_url = \"https://discord.example/hook\"\n";

    /// A reload with a faulty entry (here: a duplicate channel name) applies
    /// the rest and lists the entry; text that does not load at all (not
    /// TOML) leaves the monitors and the channels exactly as they were and
    /// says so through the configuration monitor; the next good one applies
    /// and clears both.
    #[test]
    fn a_failed_reload_keeps_the_config_and_the_channels() {
        let path = Path::new("config.toml");
        let client = Client::new();
        let initial = Arc::new(config::parse_lenient(RELOAD_BEFORE).unwrap());
        let notifier = notifications::shared(&initial, &client);
        let (tx, rx) = watch::channel(Arc::clone(&initial));

        let broken = format!(
            "{RELOAD_BEFORE}[[channels]]\nname = \"ops\"\ntype = \"slack\"\n\
             webhook_url = \"https://slack.example/hook\"\n"
        );
        let applied = apply_reload(&broken, path, &tx, &notifier, &client).expect("loads in part");
        assert_eq!(notifier.load().names().collect::<Vec<_>>(), ["ops"]);
        assert_eq!(applied.channels.len(), 1);
        assert_eq!(applied.issues.len(), 1, "{:?}", applied.issues);
        assert!(applied.issues[0].reason.contains("duplicate channel name"));

        // Not TOML at all: nothing changes but the issue.
        assert!(apply_reload("[page", path, &tx, &notifier, &client).is_none());
        let kept = rx.borrow().clone();
        assert_eq!(kept.channels.len(), 1);
        assert_eq!(kept.monitors, applied.monitors);
        assert_eq!(
            kept.issues.last().map(|issue| issue.item.as_str()),
            Some(RELOAD_ISSUE)
        );
        assert_eq!(notifier.load().names().collect::<Vec<_>>(), ["ops"]);
        // Said once however often it fails.
        assert!(apply_reload("[page!", path, &tx, &notifier, &client).is_none());
        let kept = rx.borrow().clone();
        let failures = kept
            .issues
            .iter()
            .filter(|i| i.item == RELOAD_ISSUE)
            .count();
        assert_eq!(failures, 1);

        let renamed = RELOAD_BEFORE.replace("\"ops\"", "\"oncall\"");
        let applied = apply_reload(&renamed, path, &tx, &notifier, &client).expect("loads");
        assert!(Arc::ptr_eq(&rx.borrow(), &applied));
        assert_eq!(notifier.load().names().collect::<Vec<_>>(), ["oncall"]);
        assert_eq!(applied.issues, []);
    }

    /// An entry edited into an invalid state stops: no older version of it
    /// keeps running, and the rest applies.
    #[test]
    fn a_monitor_edited_into_an_invalid_state_is_not_kept() {
        let path = Path::new("config.toml");
        let client = Client::new();
        let monitors = "[[monitors]]\nid = \"a\"\nname = \"A\"\ntarget = \"https://a.example\"\n\
             interval_secs = 60\n[[monitors]]\nid = \"b\"\nname = \"B\"\n\
             target = \"https://b.example\"\ninterval_secs = 60\n";
        let initial =
            Arc::new(config::parse_lenient(&format!("{RELOAD_BEFORE}{monitors}")).unwrap());
        let notifier = notifications::shared(&initial, &client);
        let (tx, _rx) = watch::channel(Arc::clone(&initial));

        let edited = format!(
            "{RELOAD_BEFORE}{}",
            monitors.replacen("interval_secs = 60", "interval_secs = 0", 1)
        );
        let applied = apply_reload(&edited, path, &tx, &notifier, &client).expect("loads in part");
        assert!(
            applied.find_monitor("a").is_none(),
            "the old version of a is gone"
        );
        assert!(applied.find_monitor("b").is_some());
        assert!(applied.find_monitor(config::CONFIG_MONITOR_ID).is_some());
        assert_eq!(applied.issues.len(), 1, "{:?}", applied.issues);
        assert_eq!(applied.issues[0].item, "monitor a");
    }

    /// A variable that is not set is no reason to refuse a reload: the config
    /// applies, the channel left without its secret is disabled while the
    /// other keeps delivering, and both facts are warned about by name.
    #[test]
    fn a_reload_with_an_unset_variable_applies_with_its_warnings() {
        let path = Path::new("config.toml");
        let client = Client::new();
        let initial = Arc::new(config::parse_lenient(RELOAD_BEFORE).unwrap());
        let notifier = notifications::shared(&initial, &client);
        let (tx, rx) = watch::channel(Arc::clone(&initial));

        let edited = format!(
            "{RELOAD_BEFORE}[[channels]]\nname = \"phone\"\ntype = \"gotify\"\n\
             url = \"https://gotify.example\"\n\
             token = \"${{HORA_TEST_A_VARIABLE_NOBODY_SETS}}\"\n"
        );
        let (applied, warnings) =
            config::captured_warnings(|| apply_reload(&edited, path, &tx, &notifier, &client));
        let applied = applied.expect("the reload applies");
        assert!(Arc::ptr_eq(&rx.borrow(), &applied));
        assert_eq!(applied.channels.len(), 2);
        assert_eq!(notifier.load().names().collect::<Vec<_>>(), ["ops"]);
        assert_eq!(
            warnings,
            [
                "channels[1].token: environment variable HORA_TEST_A_VARIABLE_NOBODY_SETS is \
                 not set (write ${HORA_TEST_A_VARIABLE_NOBODY_SETS:-} if it is optional, or \
                 ${HORA_TEST_A_VARIABLE_NOBODY_SETS:-fallback} for a default)",
                "channel phone: token is empty, the channel is disabled until it is set",
            ]
        );
    }

    #[test]
    fn monitors_share_a_probe_client_per_proxy() {
        let monitor = |extra: &str| {
            let config = config::parse(&format!(
                "[page]\n[server]\n[[monitors]]\nid = \"a\"\nname = \"A\"\n\
                 target = \"https://example.com\"\ninterval_secs = 60\n{extra}"
            ))
            .unwrap();
            (config.monitors[0].clone(), config)
        };
        let mut clients = ProbeClients::default();
        let (plain, plain_config) = monitor("");
        let proxied = "proxy = \"http://proxy.example:3128\"";
        for extra in [
            "",
            "timeout_secs = 5",
            proxied,
            proxied,
            "ignore_tls = true",
            // Waits longer for a connection than the shared client does.
            "timeout_secs = 30",
        ] {
            clients.get(&monitor(extra).0).unwrap();
        }
        assert_eq!(
            clients.clients.len(),
            4,
            "one client per proxy, certificate policy and connection timeout, not per monitor"
        );

        // A reload that drops the other monitors forgets their clients.
        clients.retain_used(&plain_config);
        assert_eq!(clients.clients.len(), 1);
        assert!(clients.clients.contains_key(&probe_client_key(&plain)));
    }
}
