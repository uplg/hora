//! The monitor itself (plain `hora`): the supervisor, the background tasks and
//! the HTTP server, until a shutdown signal.

use std::io::IsTerminal as _;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::Duration;

use anyhow::Context as _;
use axum::serve::ListenerExt as _;
use hora_core::config;
use tokio::sync::watch;
use tracing_subscriber::EnvFilter;

/// Run the monitor: load config, open the database, start the supervisor and
/// background tasks, and serve the status page until a shutdown signal.
#[allow(clippy::too_many_lines)] // one background task after another
pub(crate) async fn serve() -> anyhow::Result<()> {
    let config_path = config::path();
    // One for the whole run: a signal that arrives between two waits (while
    // the database is being migrated) is still there for the next one.
    let signal = shutdown_signal();
    tokio::pin!(signal);
    let bind = error_page_bind();
    let loaded = load_initial(&config_path, &bind, CONFIG_RETRY, signal.as_mut()).await;
    let Some((initial, config_text)) = loaded else {
        return Ok(()); // Shut down while waiting for a file that loads.
    };
    // Held until the process ends: `hora compact` rewrites the file and must
    // never do so under a running daemon (nor two daemons share one file).
    let _lock = hora_core::db::lock_exclusive(&initial.server.database_path)
        .context("locking the database")?;
    let sizing = hora_core::db::PoolSizing::from_settings(initial.server.database.as_ref());
    let store = hora_core::db::connect_sized(&initial.server.database_path, sizing)
        .await
        .context("opening database")?;
    // The notifier client (no proxy); per-monitor probe clients are built by the
    // supervisor so each can carry its own proxy.
    let client = hora_core::http::client(None).context("building HTTP client")?;

    // A shutdown signal lets the background tasks stop cleanly (finishing their
    // current iteration) instead of being aborted when the runtime drops. The
    // HTTP server stops accepting on the same signal.
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    // The scheduler's liveness beacon: each monitor tick bumps it, and the
    // dead-man heartbeat and /healthz read it to tell a live scheduler from a
    // wedged one. Shared with the supervisor (writers) and the web layer (reader).
    let last_tick = Arc::new(AtomicU64::new(0));

    // The supervisor owns the live config + notification channels and reconciles
    // monitor tasks on reload; other components read through its handles.
    let handle = hora_core::supervisor::start(
        initial,
        config_path,
        config_text,
        store.clone(),
        client.clone(),
        Arc::clone(&last_tick),
        shutdown_rx.clone(),
    );
    let cert_task = hora_core::cert::spawn_watcher(
        store.clone(),
        handle.config.clone(),
        handle.notifier.clone(),
        client.clone(),
        shutdown_rx.clone(),
    );

    // Mutual surveillance: the outbound dead-man heartbeat. It self-gates on the
    // [health] section and reads it live, so it is always spawned (and activates if
    // [health] is added on reload). The inbound peer-watch tasks are owned and
    // hot-reloaded by the supervisor alongside the monitors.
    let heartbeat_task = hora_core::mesh::peer::spawn_heartbeat(
        handle.config.clone(),
        store.clone(),
        client.clone(),
        Arc::clone(&handle.notifier),
        Arc::clone(&last_tick),
        Arc::clone(&handle.self_health),
        shutdown_rx.clone(),
    );

    // Per-vantage latency: poll the peers' /api/peer/monitors in the
    // background and share the snapshot with the web layer. Self-gating like
    // the heartbeat (no peers = a no-op per round).
    let vantage_map = hora_core::mesh::vantage::new_map();
    let vantage_task = hora_core::mesh::vantage::spawn_poller(
        handle.config.clone(),
        client.clone(),
        Arc::clone(&vantage_map),
        shutdown_rx.clone(),
    );

    let digest_task = hora_core::digest::spawn(
        store.clone(),
        handle.config.clone(),
        handle.notifier.clone(),
        shutdown_rx.clone(),
    );

    // Hora's own new releases, for the operator's page and channels.
    // Self-gating on `[updates] check`, read live.
    let updates = hora_core::updates::new_slot();
    let updates_task = hora_core::updates::spawn(
        store.clone(),
        handle.config.clone(),
        handle.notifier.clone(),
        client,
        Arc::clone(&updates),
        shutdown_rx.clone(),
    );

    // The built-in configuration monitor: down while the load left entries out.
    let config_task =
        hora_core::config_status::spawn(store.clone(), handle.config.clone(), shutdown_rx.clone());

    // Hora watching itself: stale monitors, stopped tasks, a dead coalescer.
    let self_task = hora_core::self_check::spawn(
        store.clone(),
        handle.config.clone(),
        Arc::clone(&handle.self_health),
        Arc::clone(&handle.connectivity),
        shutdown_rx.clone(),
    );

    // Whether this host itself is offline, and telling so afterwards.
    let connectivity_task = hora_core::connectivity::spawn(
        Arc::clone(&handle.connectivity),
        handle.notifier.clone(),
        shutdown_rx.clone(),
    );

    let prune_task =
        hora_core::maintenance::spawn_pruner(&store, handle.config.clone(), shutdown_rx);

    let (listener, connections, per_address) = listen(&handle.config.borrow().server).await?;

    let state = hora_web::AppState::new(
        store,
        handle.config.clone(),
        Arc::clone(&last_tick),
        handle.notifier.clone(),
    )
    .with_vantage(vantage_map)
    .with_updates(updates)
    .with_connectivity(Arc::clone(&handle.connectivity));
    // Build the status summary while the server comes up, so the first page
    // view finds it ready instead of waiting for it.
    state.start_refresher();
    // Connect-info gives the rate limiter the peer socket IP: the client key
    // unless `server.client_ip_header` names a trusted proxy header (forwarded
    // headers are never read by default - a direct client could forge them).
    let app = hora_web::router(state).into_make_service_with_connect_info::<std::net::SocketAddr>();

    let background = background_stopped(
        handle.task,
        [
            cert_task,
            prune_task,
            heartbeat_task,
            digest_task,
            vantage_task,
            updates_task,
            config_task,
            self_task,
            connectivity_task,
        ],
    );
    serve_until_stopped(
        listener,
        (connections, per_address),
        app,
        &shutdown_tx,
        signal,
        background,
        HTTP_DRAIN,
    )
    .await
}

/// How often a configuration that cannot be loaded at all is read again.
const CONFIG_RETRY: Duration = Duration::from_secs(5);

/// Load the configuration for the daemon through the lenient loader: faulty
/// entries are left out and logged, the rest starts. A file that cannot be
/// loaded at all (unreadable, TOML syntax, invalid global settings) does not
/// end the process - a container would only restart it in a loop: Hora
/// answers every request with 503 (the reason is in the log, never in the
/// answer: it quotes the file), and reads the file again
/// every `retry` (or at once on SIGHUP) until it loads. Returns the text with
/// the configuration: the live reload compares the file with it. `None`: shut
/// down while waiting.
async fn load_initial(
    path: &std::path::Path,
    bind: &str,
    retry: Duration,
    mut shutdown: Pin<&mut impl Future<Output = ()>>,
) -> Option<(config::Config, String)> {
    // From here on SIGHUP asks for a read, as it does once Hora runs; left
    // alone it would end the process.
    let mut hangup = Hangup::listen();
    // The reason last logged: said once, however often the file fails.
    let mut logged = String::new();
    let mut error_page = None;
    loop {
        let loaded = std::fs::read_to_string(path)
            .with_context(|| format!("reading config {}", path.display()))
            .and_then(|text| {
                // Before the load: what it warns about is logged in the zone.
                hora_core::clock::set_zone(config::peek_zone(&text));
                Ok((config::parse_lenient_at(&text, path)?, text))
            });
        match loaded {
            Ok((config, text)) => {
                tokio::select! {
                    () = stop_error_page(error_page.take()) => {}
                    () = &mut shutdown => return None,
                }
                hora_core::supervisor::log_issues(&config);
                return Some((config, text));
            }
            Err(err) => {
                let message = format!("{err:#}");
                if logged != message {
                    tracing::error!(
                        "configuration cannot be loaded, reading it again every {} s until it \
                         loads: {message}",
                        retry.as_secs()
                    );
                    logged = message;
                }
                if error_page.is_none() {
                    error_page = serve_config_error(bind).await;
                }
            }
        }
        tokio::select! {
            () = tokio::time::sleep(retry) => {}
            () = hangup.received() => {}
            () = &mut shutdown => {
                stop_error_page(error_page.take()).await;
                return None;
            }
        }
    }
}

/// SIGHUP, while no configuration is in force yet ([`hora_core::supervisor`]
/// listens for it afterwards).
struct Hangup {
    #[cfg(unix)]
    signal: Option<tokio::signal::unix::Signal>,
}

impl Hangup {
    fn listen() -> Self {
        Self {
            #[cfg(unix)]
            signal: tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())
                .inspect_err(|err| tracing::warn!("cannot listen for SIGHUP: {err}"))
                .ok(),
        }
    }

    /// Resolves at the next SIGHUP; never, where there is none.
    async fn received(&mut self) {
        #[cfg(unix)]
        if let Some(signal) = &mut self.signal
            && signal.recv().await.is_some()
        {
            return;
        }
        std::future::pending::<()>().await;
    }
}

/// Where the daemon will listen, as far as is known without a configuration:
/// `HORA_BIND` unless empty, else the default.
fn error_page_bind() -> String {
    std::env::var("HORA_BIND")
        .ok()
        .filter(|bind| !bind.is_empty())
        .unwrap_or_else(|| "127.0.0.1:8787".to_owned())
}

type ErrorPage = (
    tokio::task::JoinHandle<()>,
    tokio::sync::oneshot::Sender<()>,
);

/// While waiting for a configuration that loads: 503 on every
/// path (so `/healthz` and the container health check fail visibly), at
/// `bind`, through the same guarded listener as the real pages: a client that
/// stalls is given up on here too.
async fn serve_config_error(bind: &str) -> Option<ErrorPage> {
    let listener = match crate::listener::bind(bind).await {
        Ok(listener) => {
            let connections = crate::listener::connection_limit(
                None,
                crate::listener::open_files_limit(),
                crate::listener::memory_limit(),
            );
            crate::listener::Guarded::new(listener, connections, None)
        }
        Err(err) => {
            tracing::warn!("cannot serve the configuration error page on {bind}: {err}");
            return None;
        }
    };
    let app = axum::Router::new().fallback(|| async { config_error_answer() });
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = stopped.await;
            })
            .await;
    });
    Some((task, stop))
}

/// The answer to every request while the configuration cannot be loaded.
/// It does not say why: the reason may quote what the file holds, and this
/// page answers anyone who can reach the port. It is in the log.
fn config_error_answer() -> (axum::http::StatusCode, String) {
    (
        axum::http::StatusCode::SERVICE_UNAVAILABLE,
        format!(
            "Hora cannot load its configuration; its log says why.\n\nIt reads the file \
             again every {} s and starts as soon as it loads.\n",
            CONFIG_RETRY.as_secs()
        ),
    )
}

/// How long the error page's open requests get once a configuration loads.
/// Its answer is one line from memory: whoever has not taken it by then is
/// slow or silent, and must not keep the monitoring from starting.
const ERROR_PAGE_STOP: Duration = Duration::from_secs(2);

/// Stop the error page and release its port before the real server binds.
async fn stop_error_page(page: Option<ErrorPage>) {
    let Some((mut task, stop)) = page else { return };
    // The listener is closed at once; the wait is for the open connections.
    let _ = stop.send(());
    if tokio::time::timeout(ERROR_PAGE_STOP, &mut task)
        .await
        .is_err()
    {
        // What is left of them ends on the listener's own deadlines.
        task.abort();
        let _ = task.await;
    }
}

/// What stopping waits for besides the requests in flight, once the tasks
/// were told. The periodic tasks only finish an iteration. The supervisor
/// gets its own, longer wait: it awaits the monitor loops' last tick, then
/// the alert coalescer, which releases its grouping window and lets the
/// delivery lanes send what they hold - an alert confirmed on the way out
/// must still leave.
async fn background_stopped<const N: usize>(
    supervisor: tokio::task::JoinHandle<()>,
    periodic: [tokio::task::JoinHandle<()>; N],
) {
    let periodic = tokio::time::timeout(TASKS_STOP, async {
        // All were told together; awaiting them in turn waits for the slowest.
        for task in periodic {
            let _ = task.await;
        }
    });
    let supervisor = tokio::time::timeout(SUPERVISOR_STOP, supervisor);
    let (_, supervisor) = tokio::join!(periodic, supervisor);
    if supervisor.is_err() {
        tracing::warn!(
            "monitors or alert delivery still busy after {SUPERVISOR_STOP:?}: exiting anyway"
        );
    }
}

/// How long the requests in flight get to finish once shutdown began. Every
/// request is bounded by [`hora_web::REQUEST_TIMEOUT`] already; this is
/// shorter because a stop should not wait for the slowest request allowed:
/// a page or an API answer comes from memory in milliseconds, so ten seconds
/// only ever cut a request that was already stuck.
const HTTP_DRAIN: Duration = Duration::from_secs(10);

/// How long the periodic tasks (certificates, pruning, heartbeat, digest,
/// vantage, updates) get to finish their current iteration.
const TASKS_STOP: Duration = Duration::from_secs(5);

/// How long the supervisor gets: the monitor loops' last tick, then the alert
/// coalescer, which may hold its inbox open 15 s and gives its delivery lanes
/// 30 s to empty (`hora_core::coalesce`). Nothing waits that long when no
/// alert is on its way out; cutting it shorter (it was 5 s, with everything
/// else) lost the alerts of a stop during an outage. Docker kills after 10 s
/// unless told otherwise (`stop_grace_period`, in the deployment docs): the
/// alert then goes out at the next start.
const SUPERVISOR_STOP: Duration = Duration::from_mins(1);

/// Bind the listening socket, and settle how many connections it serves at
/// once (see [`crate::listener`]).
async fn listen(
    server: &hora_core::config::Server,
) -> anyhow::Result<(tokio::net::TcpListener, u32, Option<u32>)> {
    let bind = &server.bind;
    let listener = crate::listener::bind(bind)
        .await
        .with_context(|| format!("binding {bind}"))?;
    let connections = crate::listener::connection_limit(
        server.max_connections,
        crate::listener::open_files_limit(),
        crate::listener::memory_limit(),
    );
    let per_address = crate::listener::per_address_limit(
        server.max_connections_per_ip,
        connections,
        server.client_ip_header.is_some(),
    );
    let share = per_address.map_or_else(String::new, |share| {
        format!(", {share} for one client address")
    });
    tracing::info!(
        "hora {} listening on http://{bind} (up to {connections} connections at once{share})",
        env!("CARGO_PKG_VERSION")
    );
    Ok((listener, connections, per_address))
}

/// Serve `app` until `signal`, then stop within bounds: everything is told to
/// stop at once (`shutdown`), the requests in flight get `drain` to finish,
/// and `background` (the tasks' own bounded wait) runs beside that drain, not
/// after it.
///
/// The background tasks used to be told only once the server had drained,
/// and the drain had no bound: one request that never ended kept the monitors
/// probing and the process alive until it was killed, with no clean stop of
/// anything.
async fn serve_until_stopped(
    listener: tokio::net::TcpListener,
    (connections, per_address): (u32, Option<u32>),
    app: axum::extract::connect_info::IntoMakeServiceWithConnectInfo<
        axum::Router,
        std::net::SocketAddr,
    >,
    shutdown: &watch::Sender<bool>,
    signal: impl Future<Output = ()>,
    background: impl Future<Output = ()>,
    drain: Duration,
) -> anyhow::Result<()> {
    let mut stop = shutdown.subscribe();
    // `tap_io` changes nothing on the connection: it is the wrapper axum
    // knows how to read the peer address through.
    let listener = crate::listener::Guarded::new(listener, connections, per_address).tap_io(|_| {});
    let server = axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            // A dropped sender is a stop too.
            let _ = stop.wait_for(|stop| *stop).await;
        })
        .into_future();
    tokio::pin!(server);

    // The server only ends by itself on an error; that stops the rest too.
    let ended = tokio::select! {
        result = &mut server => Some(result),
        () = signal => None,
    };
    let _ = shutdown.send(true);

    let http = async {
        match ended {
            Some(result) => result.context("running HTTP server"),
            None => match tokio::time::timeout(drain, &mut server).await {
                Ok(result) => result.context("running HTTP server"),
                Err(_elapsed) => {
                    // Leaving drops the runtime, and their connections with it.
                    tracing::warn!("requests still in flight after {drain:?}: closing them");
                    Ok(())
                }
            },
        }
    };
    let (result, ()) = tokio::join!(http, background);
    result
}

pub(crate) fn init_tracing() {
    // Distinguish "unset" (silent default) from "set but invalid" (warn, so a
    // typo'd filter isn't silently ignored). Tracing isn't up yet, so use stderr.
    let filter = match std::env::var("HORA_LOG") {
        Ok(value) => EnvFilter::try_new(&value).unwrap_or_else(|err| {
            eprintln!("warning: invalid HORA_LOG {value:?} ({err}); using info");
            EnvFilter::new("info")
        }),
        Err(_) => EnvFilter::new("info"),
    };
    let ansi = colours_logs(
        std::io::stdout().is_terminal(),
        std::env::var_os("NO_COLOR").as_deref(),
    );
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(ansi)
        .with_timer(ZoneTimer)
        .init();
}

/// The time at the start of each log line, in the display zone (`[server]
/// timezone`) with its offset: `2026-05-14T10:03:12.123456+02:00`. In UTC,
/// and until the config is loaded, the `...Z` these lines always started with.
struct ZoneTimer;

impl tracing_subscriber::fmt::time::FormatTime for ZoneTimer {
    fn format_time(&self, w: &mut tracing_subscriber::fmt::format::Writer<'_>) -> std::fmt::Result {
        let zone = hora_core::clock::zone();
        w.write_str(&hora_core::clock::log_time(jiff::Timestamp::now(), &zone))
    }
}

/// Whether the log lines carry ANSI colours: only when standard output (where
/// they go) is a terminal, since `docker logs`, journald and a redirected file
/// keep the escape codes as noise in every line. A non-empty `NO_COLOR`
/// (<https://no-color.org>) turns them off on a terminal too.
fn colours_logs(stdout_is_terminal: bool, no_color: Option<&std::ffi::OsStr>) -> bool {
    stdout_is_terminal && no_color.is_none_or(std::ffi::OsStr::is_empty)
}

/// Resolves when the process receives a shutdown signal: Ctrl-C on every
/// platform and, on Unix, also `SIGTERM` - the signal `docker stop` and most
/// init systems send - so the server drains in-flight requests cleanly instead
/// of being killed after the grace period.
///
/// Listens from the call on, not from the first `await`: a signal that comes
/// before anybody waits (while the database is migrated) is kept, where it
/// would have ended the process on the spot.
pub(crate) fn shutdown_signal() -> impl Future<Output = ()> {
    #[cfg(unix)]
    let (interrupt, terminate) = {
        use tokio::signal::unix::{SignalKind, signal};
        let listen = |kind, name| {
            signal(kind)
                .inspect_err(|err| tracing::error!("failed to listen for {name}: {err}"))
                .ok()
        };
        (
            listen(SignalKind::interrupt(), "Ctrl-C"),
            listen(SignalKind::terminate(), "SIGTERM"),
        )
    };
    async move {
        #[cfg(unix)]
        {
            let received = async |listener: Option<tokio::signal::unix::Signal>| match listener {
                Some(mut listener) => {
                    listener.recv().await;
                }
                None => std::future::pending().await,
            };
            tokio::select! {
                () = received(interrupt) => {}
                () = received(terminate) => {}
            }
        }
        #[cfg(not(unix))]
        if let Err(err) = tokio::signal::ctrl_c().await {
            tracing::error!("failed to listen for Ctrl-C: {err}");
            std::future::pending::<()>().await;
        }
        tracing::info!("shutting down");
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use tokio::sync::{Notify, oneshot, watch};

    use super::{colours_logs, load_initial, serve_until_stopped};

    /// A config file of its own, removed on drop.
    struct ConfigFile(std::path::PathBuf);

    impl ConfigFile {
        fn new(label: &str, text: &str) -> Self {
            let name = format!("hora-serve-{label}-{}.toml", std::process::id());
            let path = std::env::temp_dir().join(name);
            std::fs::write(&path, text).expect("write");
            Self(path)
        }
    }

    impl Drop for ConfigFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    /// An address nobody listens on.
    fn free_address() -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        listener.local_addr().expect("address").to_string()
    }

    /// Connect once the error page is up, and send half a request.
    async fn stalled_client(bind: &str) -> std::net::TcpStream {
        for _ in 0..200 {
            if let Ok(mut client) = std::net::TcpStream::connect(bind) {
                client.write_all(b"GET / HTTP/1.1\r\nhost:").expect("send");
                // Long enough for the server to have read it.
                tokio::time::sleep(Duration::from_millis(200)).await;
                return client;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the error page never came up on {bind}");
    }

    /// A client that never finishes its request used to hold the error page,
    /// and with it the start of every monitor, for as long as it liked.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stalled_client_does_not_hold_the_recovery_from_a_broken_config() {
        let file = ConfigFile::new("recovers", "[page");
        let (bind, path) = (free_address(), file.0.clone());
        let waiting = tokio::spawn({
            let bind = bind.clone();
            async move {
                let never = std::pin::pin!(std::future::pending::<()>());
                load_initial(&path, &bind, Duration::from_millis(50), never).await
            }
        });
        let client = stalled_client(&bind).await;
        std::fs::write(&file.0, "[page]\n[server]\n").expect("write");
        let (_, text) = tokio::time::timeout(Duration::from_secs(20), waiting)
            .await
            .expect("the client holds nothing")
            .expect("no panic")
            .expect("loaded");
        assert_eq!(text, "[page]\n[server]\n");
        // The port is free for the real server, the client still there.
        crate::listener::bind(&bind)
            .await
            .expect("the port is released");
        drop(client);
    }

    /// Nor does it hold a stop.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stalled_client_does_not_hold_a_stop_without_a_config() {
        let file = ConfigFile::new("stops", "[page");
        let (bind, path) = (free_address(), file.0.clone());
        let (signal, signalled) = oneshot::channel::<()>();
        let waiting = tokio::spawn({
            let bind = bind.clone();
            async move {
                let stop = std::pin::pin!(async {
                    let _ = signalled.await;
                });
                load_initial(&path, &bind, Duration::from_hours(1), stop).await
            }
        });
        let client = stalled_client(&bind).await;
        signal.send(()).expect("waiting");
        let loaded = tokio::time::timeout(Duration::from_secs(20), waiting)
            .await
            .expect("the client holds nothing")
            .expect("no panic");
        assert!(loaded.is_none());
        drop(client);
    }

    /// Send `request` whole and read until the server closes.
    async fn exchange(address: std::net::SocketAddr, request: &'static [u8]) -> Vec<u8> {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let mut client = tokio::net::TcpStream::connect(address)
            .await
            .expect("connect");
        client.write_all(request).await.expect("send");
        let mut answer = Vec::new();
        // Closing on bytes it has not read, the server may reset instead.
        let read = client.read_to_end(&mut answer);
        let _ = tokio::time::timeout(Duration::from_secs(10), read)
            .await
            .expect("the server closes the connection");
        answer
    }

    /// HTTP/2 in clear text is refused through the whole stack: axum would
    /// speak it (reqwest's `http2` feature turns it on for the binary), and
    /// its control frames keep a connection past every deadline. HTTP/1 is
    /// served as before.
    #[tokio::test]
    async fn an_http2_client_is_closed_and_http1_served() {
        let app = axum::Router::new()
            .route("/", axum::routing::get(|| async { "hello" }))
            .into_make_service_with_connect_info::<std::net::SocketAddr>();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        let (shutdown, _stopping) = watch::channel(false);
        let (signal, signalled) = oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let signal = async {
                let _ = signalled.await;
            };
            let drain = Duration::from_secs(5);
            serve_until_stopped(
                listener,
                (64, None),
                app,
                &shutdown,
                signal,
                std::future::ready(()),
                drain,
            )
            .await
        });

        // The preface and an empty SETTINGS frame.
        let http2 = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n\0\0\0\x04\0\0\0\0\0";
        let answer = exchange(address, http2).await;
        assert!(answer.is_empty(), "spoke HTTP/2: {answer:?}");

        let http1 = b"GET / HTTP/1.1\r\nhost: hora\r\nconnection: close\r\n\r\n";
        let answer = String::from_utf8(exchange(address, http1).await).expect("text");
        assert!(answer.starts_with("HTTP/1.1 200 OK"), "{answer}");
        assert!(answer.ends_with("hello"), "{answer}");

        signal.send(()).expect("the server is running");
        let result = tokio::time::timeout(Duration::from_secs(10), server).await;
        assert!(result.expect("stops").expect("no panic").is_ok());
    }

    /// A pipe (`docker logs`, journald) gets plain lines; so does a terminal
    /// whose user set `NO_COLOR`.
    #[test]
    fn logs_are_coloured_only_on_a_terminal() {
        use std::ffi::OsStr;
        assert!(colours_logs(true, None));
        assert!(!colours_logs(false, None));
        assert!(!colours_logs(true, Some(OsStr::new("1"))));
        // The convention: an empty NO_COLOR is as good as unset.
        assert!(colours_logs(true, Some(OsStr::new(""))));
        assert!(!colours_logs(false, Some(OsStr::new(""))));
    }

    /// While no configuration loads, every request gets a 503 a health check
    /// sees, and is sent to the log for the reason: the answer itself never
    /// quotes the file.
    #[test]
    fn the_config_error_answer_is_a_503_that_points_at_the_log() {
        let (status, body) = super::config_error_answer();
        assert_eq!(status, axum::http::StatusCode::SERVICE_UNAVAILABLE);
        assert!(body.contains("its log says why"), "{body}");
        assert!(body.contains("every 5 s"), "{body}");
    }

    /// A request that never ends must not hold the stop: the background tasks
    /// hear of it at once, and the server gives up on the request after the
    /// drain. (Waiting for the server first, without a bound, this test never
    /// finishes.)
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_request_that_never_ends_does_not_hold_the_stop() {
        const DRAIN: Duration = Duration::from_millis(300);

        let entered = Arc::new(Notify::new());
        let app = axum::Router::new()
            .route(
                "/hang",
                axum::routing::get({
                    let entered = Arc::clone(&entered);
                    move || {
                        let entered = Arc::clone(&entered);
                        async move {
                            entered.notify_one();
                            std::future::pending::<()>().await;
                        }
                    }
                }),
            )
            .into_make_service_with_connect_info::<std::net::SocketAddr>();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");

        let (shutdown, mut stopping) = watch::channel(false);
        let (signal, signalled) = oneshot::channel::<()>();
        let (told, told_at) = oneshot::channel::<Instant>();
        let background = async move {
            let _ = stopping.wait_for(|stop| *stop).await;
            let _ = told.send(Instant::now());
        };
        let server = tokio::spawn(async move {
            serve_until_stopped(
                listener,
                (64, None),
                app,
                &shutdown,
                async {
                    let _ = signalled.await;
                },
                background,
                DRAIN,
            )
            .await
        });

        // One request in flight, in its handler for good.
        let mut client = std::net::TcpStream::connect(address).expect("connect");
        client
            .write_all(b"GET /hang HTTP/1.1\r\nhost: hora\r\n\r\n")
            .expect("request");
        entered.notified().await;

        let began = Instant::now();
        signal.send(()).expect("the server is running");
        let result = tokio::time::timeout(Duration::from_secs(10), server)
            .await
            .expect("the stop is bounded")
            .expect("no panic");
        assert!(result.is_ok(), "{result:?}");
        let took = began.elapsed();
        assert!(took >= DRAIN, "the request got its drain ({took:?})");

        // The background tasks were told before the drain ran out, not after.
        let told = told_at.await.expect("the background was told");
        assert!(told.duration_since(began) < DRAIN);
        drop(client);
    }
}
