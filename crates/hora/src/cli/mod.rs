//! The one-shot subcommands, one file per family, and what they share: the
//! error type, argument parsing helpers and the database opener.

pub(crate) mod admin;
pub(crate) mod annotations;
pub(crate) mod compact;
pub(crate) mod history;
pub(crate) mod peers;
pub(crate) mod probe;
#[cfg(test)]
mod tests;
pub(crate) mod tune;

use std::fmt::Write as _;
use std::process::ExitCode;

use anyhow::Context as _;
use hora_core::config;

/// Why a command ended unsuccessfully, turned into stderr output and an exit
/// code by [`CliError::report`].
#[derive(Debug)]
pub(crate) enum CliError {
    /// A malformed invocation (missing argument, bad flag value, unknown id):
    /// the message, usually a usage line, goes to stderr verbatim.
    Usage(String),
    /// The command ran and reached a negative verdict (delivery failed, a
    /// capability is missing, no such incident): the message goes to stderr
    /// verbatim.
    Failed(String),
    /// A negative verdict already printed on stdout (a down probe, peer
    /// drift): nothing more to say, only the exit code.
    Silent,
    /// Anything else (config, database, I/O), printed exactly as an error
    /// returned from `main` always was: `Error: ...` with its causes.
    Other(anyhow::Error),
}

impl<E: Into<anyhow::Error>> From<E> for CliError {
    fn from(err: E) -> Self {
        Self::Other(err.into())
    }
}

impl CliError {
    /// Print the error and return the process exit code. Every failure exits
    /// 1, usage errors included: scripts already gate on that (`hora probe url
    /// && deploy`), so the conventional 2 for usage would be a breaking change.
    pub(crate) fn report(self) -> ExitCode {
        match self {
            Self::Usage(message) | Self::Failed(message) => eprintln!("{message}"),
            Self::Silent => {}
            Self::Other(err) => eprintln!("Error: {err:?}"),
        }
        ExitCode::FAILURE
    }
}

/// Write to stdout: what `println!` and `print!` are in this binary (see
/// `main.rs`). A reader that left early (`| head -1`) is no error: the rest
/// of the output is dropped and the command finishes what it is doing - it
/// may be rewriting the database - with its own exit code.
pub(crate) fn print(args: std::fmt::Arguments<'_>) {
    print_to(&mut std::io::stdout().lock(), args);
}

fn print_to(out: &mut impl std::io::Write, args: std::fmt::Arguments<'_>) {
    if let Err(err) = out.write_fmt(args)
        && err.kind() != std::io::ErrorKind::BrokenPipe
    {
        // As the standard macros do: a full disk must not pass for success.
        panic!("failed printing to stdout: {err}");
    }
}

/// A [`CliError::Usage`] from any message.
pub(crate) fn usage(message: impl Into<String>) -> CliError {
    CliError::Usage(message.into())
}

/// An optional `[limit]` argument (default 20, at least 1); `usage_line` is
/// the error when it is not a number.
pub(crate) fn parse_limit(raw: Option<&String>, usage_line: &str) -> Result<i64, CliError> {
    raw.map_or(Ok(20), |raw| raw.parse::<i64>())
        .map(|limit| limit.max(1))
        .map_err(|_| usage(usage_line))
}

/// The longest `--days`: a century, more than any history, and far from
/// overflowing once in seconds.
const MAX_DAYS: i64 = 36_500;

/// A `--days N` value: a whole number of days, at least one.
pub(crate) fn parse_days(raw: Option<&String>) -> Result<i64, CliError> {
    raw.and_then(|raw| raw.parse::<i64>().ok())
        .filter(|days| (1..=MAX_DAYS).contains(days))
        .ok_or_else(|| {
            usage(format!(
                "--days must be a number of days from 1 to {MAX_DAYS}"
            ))
        })
}

/// The configured monitor `id`, or a usage error listing the configured ids:
/// a typo'd id fails loudly rather than testing, tuning or silencing nothing.
pub(crate) fn find_monitor<'c>(
    config: &'c hora_core::config::Config,
    id: &str,
) -> Result<&'c hora_core::config::Monitor, CliError> {
    config
        .find_monitor(id)
        .ok_or_else(|| unknown_monitor(config, id))
}

/// The usage error for an unknown monitor id, listing the configured ones.
pub(crate) fn unknown_monitor(config: &hora_core::config::Config, id: &str) -> CliError {
    let mut message = format!("Unknown monitor {id:?}. Configured ids:");
    for monitor in &config.monitors {
        let _ = write!(message, "\n  {}", monitor.id);
    }
    usage(message)
}

/// Resolve an incident argument: a numeric id, or `last` for the most recent
/// incident.
pub(crate) async fn resolve_incident_id(
    store: &hora_core::db::Store,
    arg: &str,
) -> Result<i64, CliError> {
    if arg == "last" {
        return hora_core::db::latest_incident_id(store)
            .await?
            .ok_or_else(|| CliError::Failed("No incidents recorded yet.".to_owned()));
    }
    arg.parse().map_err(|_| {
        usage(format!(
            "Invalid incident id {arg:?} (a number, or 'last')."
        ))
    })
}

/// The error for an incident id that matches no row.
pub(crate) fn no_such_incident(id: i64) -> CliError {
    CliError::Failed(format!(
        "No incident #{id}. 'hora incidents' lists the recent ones."
    ))
}

pub(crate) fn print_help() {
    println!("Hora - a tiny self-hosted uptime monitor");
    println!();
    println!("Usage: hora [COMMAND]");
    println!();
    println!("Commands:");
    println!("  import kuma <file>  Convert an Uptime Kuma backup JSON to Hora TOML (stdout)");
    println!("  check [--strict]    Validate the configuration, print its warnings and exit");
    println!("                      (--strict: a warning fails the check too)");
    println!("  doctor              Diagnose the runtime environment (IPv6, ICMP socket,");
    println!("                      DNS resolver, listen port, database)");
    println!("  tune [id] [--days N]  Replay stored history against other fail_threshold /");
    println!("                      degraded_over_ms settings and recommend per monitor");
    println!("  probe <id|target> [--confirm] [--kind http|tcp|icmp|dns]");
    println!("                      One-shot ad-hoc probe; --confirm asks the peers their verdict");
    println!("                      (an ad-hoc http target also takes --method GET|HEAD and");
    println!("                      --expect 200,401)");
    println!("  test-alert [id]     Send a test down + recovered through the configured");
    println!("                      channels (all of them, or the routed ones of monitor [id])");
    println!("  silence <ids> <for> [reason]  Mute alerts for monitors (comma-separated ids");
    println!("                      or 'all') for a duration like 10m or 1h30m (max 7d)");
    println!("  silence list        Show the active silences");
    println!("  announce <title> [body] [--severity s] [--until 4h|18:00]");
    println!("                      Pin a public banner on the status page");
    println!("  announce list / clear  Show or remove the pinned announcements");
    println!("                      ('hora announce -- clear ...' pins a title starting");
    println!("                      with list or clear)");
    println!("  silence clear       Remove every silence");
    println!("  maintenance plan (--host <name> | --monitors <ids|all>) [--at <when>]");
    println!("                      --for <duration> <reason...>");
    println!("                      Plan a maintenance window (shown on the page, alerts");
    println!("                      muted, announced to the peers for this node's host)");
    println!("  maintenance list    Show the planned and active windows");
    println!("  maintenance cancel <id>  Cancel one");
    println!("  top [--url U] [--token T] [--interval S]");
    println!("                      Live terminal dashboard over the JSON API");
    println!("  digest              Print the weekly digest (a dry run of [digest])");
    println!("  report [YYYY-MM]    Print the monthly SLA report (default: last month;");
    println!("                      the printable page is /report/YYYY-MM)");
    println!("  incidents [limit]   List recent incidents with their ids");
    println!("  annotate <id> <note>  Attach a note to an incident ('last' targets the");
    println!("                      most recent one; an empty note clears it)");
    println!("  event <title...>    Record an event marker (\"deploy api v2.3\"): shown on");
    println!("                      the charts and correlated into incidents");
    println!("  event list [limit]  List the recent event markers ('hora event -- list ...'");
    println!("                      records a title that starts with the word list)");
    println!("  postmortem <id|last>  Print an incident's auto-generated markdown");
    println!("                      post-mortem (the web twin is /incident/{{id}})");
    println!("  timeline [--days N] Unified chronology: downs/recoveries, events,");
    println!("                      pushed alerts, announcements, silences (default 7d)");
    println!("  peers diff          Compare this node's monitors with each peer's (the");
    println!("                      alignment multi-vantage confirmation relies on)");
    println!("  backup <dest.db>    Snapshot the database with VACUUM INTO");
    println!("  compact [--dry-run] [--purge-removed] [--keep]");
    println!("                      Apply the retention now and shrink the file (stop");
    println!("                      the daemon first; --keep leaves the original as .bak).");
    println!("                      --dry-run measures each table and the gain instead");
    println!("  --version, -V       Show the version");
    println!("  --help, -h          Show this help message");
}

/// The CLI's hold on `<db>.writers.lock`, kept for the life of the process
/// (one command per process): see [`hora_core::db::lock_writers`].
static WRITERS_LOCK: std::sync::OnceLock<Option<hora_core::db::DbLock>> =
    std::sync::OnceLock::new();

/// Take `<db>.writers.lock` shared, like every command that opens the
/// database: refuses while `hora compact` rewrites the file.
pub(crate) fn hold_writers_lock(path: &str) -> anyhow::Result<()> {
    if WRITERS_LOCK.get().is_none() {
        let lock = hora_core::db::lock_writers(path, false).map_err(|err| match err {
            hora_core::db::LockError::Busy(_) => {
                anyhow::anyhow!("hora compact is rewriting {path} - try again once it has finished")
            }
            other @ hora_core::db::LockError::Io(..) => anyhow::Error::new(other),
        })?;
        let _ = WRITERS_LOCK.set(lock);
    }
    Ok(())
}

/// Open the daemon's database for a CLI subcommand. Neither creates nor
/// migrates it: only the daemon does, and `hora compact`, which has the
/// database to itself. A daemon of the version before may still be running on
/// it, and must not have its schema changed by a command that only reads.
pub(crate) async fn open_database()
-> anyhow::Result<(hora_core::config::Config, hora_core::db::Store)> {
    use hora_core::db::SchemaState;
    let (config, store) = open_database_as_is().await?;
    let path = &config.server.database_path;
    match hora_core::db::schema_state(&store).await? {
        SchemaState::Current => Ok((config, store)),
        SchemaState::Behind => anyhow::bail!(
            "the database {path} is still in the format of an older Hora: restart the daemon on \
             version {} (it converts the database as it starts), then run this command again",
            env!("CARGO_PKG_VERSION")
        ),
        SchemaState::Ahead => anyhow::bail!(
            "the database {path} was written by a newer Hora than this command ({}): use the \
             daemon's own version",
            env!("CARGO_PKG_VERSION")
        ),
    }
}

/// [`open_database`] whatever version wrote the schema, for a command that
/// does not depend on it (`hora compact --dry-run`).
pub(crate) async fn open_database_as_is()
-> anyhow::Result<(hora_core::config::Config, hora_core::db::Store)> {
    let config = load_config()?;
    let path = &config.server.database_path;
    require_database(path)?;
    hold_writers_lock(path)?;
    let sizing = hora_core::db::PoolSizing::from_settings(config.server.database.as_ref());
    // An in-memory database is this process's own: new, so to be created.
    let store = if path == ":memory:" {
        hora_core::db::connect_sized(path, sizing).await
    } else {
        hora_core::db::connect_existing(path, sizing).await
    }
    .context("opening database")?;
    Ok((config, store))
}

/// Refuse to go on without a database: a missing file means the config points
/// somewhere the daemon never wrote (a different working directory, usually),
/// and silently creating an empty one there would only hide the mistake.
fn require_database(path: &str) -> anyhow::Result<()> {
    hora_core::db::check_not_lost(path)?;
    if path != ":memory:" && !path.starts_with("file:") && !std::path::Path::new(path).exists() {
        anyhow::bail!(
            "database {path} not found - run from the daemon's working directory, \
             or point HORA_CONFIG at its config"
        );
    }
    Ok(())
}

/// The configuration the daemon would load. The hours this command prints
/// are then in its `[server] timezone`, like the daemon's pages.
pub(crate) fn load_config() -> anyhow::Result<hora_core::config::Config> {
    let config = config::load_from(&config::path()).context("loading configuration")?;
    hora_core::clock::set_zone(config.server.zone());
    Ok(config)
}

/// Open the database for `hora compact`, which already holds both of its
/// locks: migrated if need be, since no daemon can be running on it.
pub(crate) async fn open_database_alone(
    config: &hora_core::config::Config,
) -> anyhow::Result<hora_core::db::Store> {
    let path = &config.server.database_path;
    require_database(path)?;
    let sizing = hora_core::db::PoolSizing::from_settings(config.server.database.as_ref());
    hora_core::db::connect_sized(path, sizing)
        .await
        .context("opening database")
}

/// `"1 day"` / `"30 days"` - the only place the lookback is pluralised.
pub(crate) fn days_label(days: i64) -> String {
    format!("{days} day{}", if days == 1 { "" } else { "s" })
}
