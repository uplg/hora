//! The validation pass run once at load: everything serde's types cannot
//! express (cross-references, bounds, mutually exclusive fields).

mod monitor;

use std::collections::{BTreeMap, HashMap, HashSet};

use super::{Channel, Config, ConfigIssue, Kind, Secret, parse_cron};
pub(crate) use monitor::monitor_from_raw;

/// The shortest access token Hora accepts. Tokens are compared online, behind
/// a rate limit, so the bound is about guessability, not offline cracking:
/// 16 characters rule out the words and short numbers people type by hand.
pub const MIN_TOKEN_CHARS: usize = 16;

/// A configured access token must be non-empty: an empty one (often the result
/// of an unset `${VAR}` expanding to "") would authorize a blank `?token=`, since
/// the constant-time compare treats `"" == ""` as a match. It must also be at
/// least [`MIN_TOKEN_CHARS`] long: a short token guards an endpoint in name
/// only, and a warning in the log is not where that gets noticed.
fn validate_token(label: &str, token: Option<&Secret>) -> anyhow::Result<()> {
    if let Some(token) = token {
        anyhow::ensure!(!token.is_empty(), "{label} must not be empty");
        anyhow::ensure!(
            token.as_ref().chars().count() >= MIN_TOKEN_CHARS,
            "{label} is too short: use at least {MIN_TOKEN_CHARS} characters \
             (e.g. `openssl rand -hex 16`)"
        );
    }
    Ok(())
}

/// A token this node *sends* (a peer's `ping_token`): non-empty, but its
/// length is the receiver's rule - an external dead-man service hands out
/// whatever it hands out - so a short one only warns.
fn validate_outbound_token(label: &str, token: Option<&Secret>) -> anyhow::Result<()> {
    if let Some(token) = token {
        anyhow::ensure!(!token.is_empty(), "{label} must not be empty");
        if token.as_ref().chars().count() < MIN_TOKEN_CHARS {
            tracing::warn!(
                "{label} is short (under {MIN_TOKEN_CHARS} chars); prefer a long random token"
            );
        }
    }
    Ok(())
}

/// Whether a URL targets this very host (`localhost`, `127.0.0.0/8`, `::1`):
/// the one place cleartext http carries no network risk.
fn is_loopback_url(raw: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(raw) else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    bare.eq_ignore_ascii_case("localhost")
        || bare
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Whether `raw` is a cleartext http URL. Asked of the parsed URL: a scheme
/// is case-insensitive, and `HTTP://` is no more private than `http://`.
fn is_cleartext_url(raw: &str) -> bool {
    reqwest::Url::parse(raw).is_ok_and(|url| url.scheme() == "http")
}

/// Whether `raw` is an http(s) URL with a host.
pub(super) fn is_http_url(raw: &str) -> bool {
    reqwest::Url::parse(raw)
        .is_ok_and(|url| matches!(url.scheme(), "http" | "https") && url.host_str().is_some())
}

/// Upper bound on every configured period (`interval_secs`, `timeout_secs`,
/// `expect_every_secs`): 30 days. Nothing sensible is slower, and a typo'd
/// huge value would overflow `Instant` arithmetic in the tick timers - a panic
/// (which aborts the daemon in a release build) instead of a load error.
pub(super) const MAX_PERIOD_SECS: u64 = 30 * 24 * 3600;

/// A period in seconds must be positive and at most [`MAX_PERIOD_SECS`].
fn validate_period(label: &str, secs: u64) -> anyhow::Result<()> {
    anyhow::ensure!(secs > 0, "{label} must be > 0");
    anyhow::ensure!(
        secs <= MAX_PERIOD_SECS,
        "{label} must be at most {MAX_PERIOD_SECS} (30 days)"
    );
    Ok(())
}

/// The longest `host` label: a machine's short name, not a description.
const MAX_HOST_CHARS: usize = 64;

/// A `host` label (on a monitor, a peer or `[health]`) is free text, kept
/// short and printable: it travels in a query string, in a heartbeat and
/// into the peers' logs, and two labels must compare equal when they read
/// the same - so no blank, no surrounding space and no control character.
pub(super) fn validate_host_label(label: &str, host: Option<&str>) -> anyhow::Result<()> {
    let Some(host) = host else { return Ok(()) };
    anyhow::ensure!(!host.is_empty(), "{label} must not be empty");
    anyhow::ensure!(
        host.trim() == host && !host.chars().any(char::is_control),
        "{label} {host:?} must not start or end with a space, nor hold control characters"
    );
    anyhow::ensure!(
        host.chars().count() <= MAX_HOST_CHARS,
        "{label} must be at most {MAX_HOST_CHARS} characters"
    );
    Ok(())
}

/// Ids that appear in URLs (`/api/badge/{id}`, `/api/push/{id}`) must stay
/// URL-safe.
pub(super) fn is_url_safe_id(id: &str) -> bool {
    id.chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// The configured channels by name, each with whether it can send (see
/// [`Channel::disabled_reason`]).
type Channels<'a> = HashMap<&'a str, bool>;

/// The most addresses `[connectivity] targets` holds: all are asked at once.
const MAX_REFERENCES: usize = 16;

fn validate_connectivity(connectivity: &super::Connectivity) -> anyhow::Result<()> {
    let targets = &connectivity.targets;
    anyhow::ensure!(
        !connectivity.check || !targets.is_empty(),
        "connectivity.targets is empty: list at least one host:port, or set check = false"
    );
    anyhow::ensure!(
        targets.len() <= MAX_REFERENCES,
        "connectivity.targets holds {} addresses, at most {MAX_REFERENCES} are allowed",
        targets.len()
    );
    for target in targets {
        anyhow::ensure!(
            !target.contains(char::is_whitespace)
                && super::split_host_port(target).is_some_and(|(_, port)| port != 0),
            "connectivity.targets: {target:?} must be host:port (IPv6 as [::1]:443)"
        );
    }
    Ok(())
}

/// Every `notify` route must name a configured channel. One that leads to
/// disabled channels only is a warning: it alerts nobody.
fn validate_routes(
    owner: &str,
    routes: Option<&[String]>,
    channels: &Channels<'_>,
) -> anyhow::Result<()> {
    let routes = routes.unwrap_or_default();
    let mut delivers = routes.is_empty();
    for route in routes {
        let Some(enabled) = channels.get(route.as_str()) else {
            anyhow::bail!("{owner}: notify references unknown channel {route:?}");
        };
        delivers |= *enabled;
    }
    if !delivers {
        tracing::warn!("{owner}: every channel in notify is disabled, nobody is alerted");
    }
    Ok(())
}

/// The server's tokens: each one strong enough, the read-only one apart from
/// the operator's, and a group token for a group that exists.
fn validate_tokens(config: &Config) -> anyhow::Result<()> {
    validate_token("server.auth_token", config.server.auth_token.as_ref())?;
    validate_token("server.view_token", config.server.view_token.as_ref())?;
    // The same secret in both would make the "read-only" token the operator's:
    // the operator token is matched first.
    if let (Some(operator), Some(view)) = (&config.server.auth_token, &config.server.view_token) {
        anyhow::ensure!(
            operator != view,
            "server.view_token must differ from server.auth_token (it is the read-only token)"
        );
    }
    for (group, token) in &config.server.group_tokens {
        validate_token(&format!("server.group_tokens[{group:?}]"), Some(token))?;
        // A token for a group no monitor belongs to guards nothing - that is
        // a typo'd group name, not a future plan.
        anyhow::ensure!(
            config
                .monitors
                .iter()
                .any(|monitor| monitor.group.as_deref() == Some(group)),
            "server.group_tokens: no monitor belongs to group {group:?}"
        );
    }
    Ok(())
}

/// One token used for two roles.
pub(super) struct TokenClash {
    pub(super) issue: ConfigIssue,
    /// The group whose `server.group_tokens` entry it is, if it is one.
    pub(super) group: Option<String>,
}

/// The tokens that grant more than their holder was meant to have: a group
/// token that is the operator's, the read-only one or another group's, a
/// `push_token` or `listen_token` that is also one of the server's.
/// `view_token` against `auth_token` is [`validate_tokens`]' business. A
/// strict load refuses the first; a lenient one reports them all (see
/// `lenient::report_token_clashes`). The messages never quote a token.
pub(super) fn token_clashes(config: &Config) -> Vec<TokenClash> {
    let server = &config.server;
    // Sorted: the issues must not change order from one load to the next.
    let groups: BTreeMap<&String, &Secret> = server.group_tokens.iter().collect();
    let mut holders: Vec<(String, &Secret)> = Vec::new();
    holders.extend(
        [
            ("server.auth_token", &server.auth_token),
            ("server.view_token", &server.view_token),
        ]
        .into_iter()
        .filter_map(|(label, token)| Some((label.to_owned(), token.as_ref()?))),
    );
    holders.extend(
        groups
            .iter()
            .map(|(group, token)| (format!("server.group_tokens[{group:?}]"), *token)),
    );
    let clash = |label: &str, token: &Secret| {
        holders
            .iter()
            .find(|(other, held)| other != label && *held == token)
            .map(|(other, _)| other.clone())
    };

    let mut clashes = Vec::new();
    for (group, token) in &groups {
        let label = format!("server.group_tokens[{group:?}]");
        if let Some(other) = clash(&label, token) {
            clashes.push(TokenClash {
                issue: ConfigIssue::new(
                    label,
                    format!("must differ from {other}: its holder has that access too"),
                ),
                group: Some((*group).clone()),
            });
        }
    }
    let inbound = config
        .monitors
        .iter()
        .map(|m| (format!("monitor {}", m.id), "push_token", &m.push_token))
        .chain(
            config
                .peers
                .iter()
                .map(|p| (format!("peer {}", p.id), "listen_token", &p.listen_token)),
        );
    for (owner, key, token) in inbound {
        if let Some(other) = token.as_ref().and_then(|token| clash("", token)) {
            clashes.push(TokenClash {
                issue: ConfigIssue::new(
                    owner,
                    format!("{key} must differ from {other}: whoever sends it has that access too"),
                ),
                group: None,
            });
        }
    }
    clashes
}

pub(super) fn validate(config: &Config) -> anyhow::Result<()> {
    validate_tokens(config)?;
    warn_server_ineffective(&config.server);
    let channel_names = validate_channels(config)?;
    crate::mqtt::validate(config)?;
    validate_tuning(config)?;
    if config.alerts.repeat_alert_secs > 0 {
        validate_period("alerts.repeat_alert_secs", config.alerts.repeat_alert_secs)?;
    }
    validate_windows(config)?;
    warn_ineffective(config);

    let mut seen = HashSet::new();
    for monitor in &config.monitors {
        anyhow::ensure!(!monitor.id.is_empty(), "monitor id must not be empty");
        // The id appears in URLs (`/api/badge/{id}`, `/api/push/{id}`), so keep it
        // URL-safe.
        anyhow::ensure!(
            is_url_safe_id(&monitor.id),
            "monitor id {:?} must be alphanumeric, '-' or '_'",
            monitor.id
        );
        anyhow::ensure!(
            seen.insert(monitor.id.as_str()),
            "duplicate monitor id: {}",
            monitor.id
        );
        validate_monitor_periods(monitor)?;
        // A probe outliving its interval delays the next tick (the scheduler
        // never overlaps probes), so the effective cadence is the timeout,
        // not the interval. Push and MQTT monitors probe nothing; their
        // timeout is inert.
        if !matches!(monitor.kind(), Kind::Push | Kind::Mqtt)
            && monitor.timeout_secs > monitor.interval_secs
        {
            tracing::warn!(
                "monitor {}: timeout_secs ({}) exceeds interval_secs ({}) - a hung probe \
                 delays the next check by up to the timeout",
                monitor.id,
                monitor.timeout_secs,
                monitor.interval_secs
            );
        }
        // A private monitor without a configured token would be visible to no
        // one at all - fail fast rather than silently hide it. (Emptiness is
        // already rejected by validate_token above, so presence is enough.)
        anyhow::ensure!(
            monitor.public
                || config.server.auth_token.is_some()
                || config.server.view_token.is_some(),
            "monitor {}: public = false requires server.auth_token or server.view_token \
             to be set",
            monitor.id
        );
        // Anonymous viewers never see a private monitor, so the opt-in is inert;
        // warn rather than fail, since `public` may be toggled temporarily.
        if monitor.public_error_detail && !monitor.public {
            tracing::warn!(
                "monitor {}: public_error_detail has no effect on a private monitor",
                monitor.id
            );
        }
        validate_token(
            &format!("monitor {}: push_token", monitor.id),
            monitor.push_token.as_ref(),
        )?;
        validate_push_auth(monitor)?;
        validate_routes(
            &format!("monitor {}", monitor.id),
            monitor.notify.as_deref(),
            &channel_names,
        )?;
    }

    validate_kuma_push(config, &seen)?;
    crate::topology::validate_dag(&config.monitors)?;

    validate_peers(config, &seen, &channel_names)?;
    warn_shared_listen_tokens(config);
    validate_hosts(config)?;

    validate_confirm(config)?;
    validate_exec(config)?;
    validate_digest(config, &channel_names)?;
    validate_connectivity(&config.connectivity)?;
    validate_routes("updates", config.updates.notify.as_deref(), &channel_names)?;
    validate_routes(
        "alerts.notify_unconfirmed",
        config.alerts.notify_unconfirmed.as_deref(),
        &channel_names,
    )?;
    validate_reserved_ids(config)?;
    for (section, builtin) in [
        ("config_monitor", &config.config_monitor),
        ("self_monitor", &config.self_monitor),
    ] {
        if let Some(builtin) = builtin {
            validate_routes(section, builtin.notify.as_deref(), &channel_names)?;
            if let Some(secs) = builtin.repeat_alert_secs.filter(|secs| *secs > 0) {
                validate_period(&format!("{section}.repeat_alert_secs"), secs)?;
            }
        }
    }
    Ok(())
}

/// A monitor's intervals and its retention are in bounds.
fn validate_monitor_periods(monitor: &super::Monitor) -> anyhow::Result<()> {
    validate_period(
        &format!("monitor {} interval_secs", monitor.id),
        monitor.interval_secs,
    )?;
    validate_period(
        &format!("monitor {} timeout_secs", monitor.id),
        monitor.timeout_secs,
    )?;
    if let Some(secs) = monitor.repeat_alert_secs.filter(|secs| *secs > 0) {
        validate_period(&format!("monitor {} repeat_alert_secs", monitor.id), secs)?;
    }
    anyhow::ensure!(
        monitor.retention_days != Some(0),
        "monitor {}: {RETENTION_TOO_SHORT}",
        monitor.id
    );
    Ok(())
}

/// The built-in monitors' ids are their own: no configured monitor may take
/// one, nor a watched peer's `listen_id` (both would be pushed to at
/// `/api/push/{id}`, which refuses it).
fn validate_reserved_ids(config: &Config) -> anyhow::Result<()> {
    for reserved in [super::CONFIG_MONITOR_ID, super::SELF_MONITOR_ID] {
        if config.find_monitor(reserved).is_some() {
            anyhow::bail!("monitor {reserved}: the id is reserved for a built-in monitor");
        }
        for peer in config.peers.iter().filter(|peer| peer.is_watched()) {
            anyhow::ensure!(
                peer.listen_id() != reserved,
                "peer {}: listen_id {reserved:?} is reserved for a built-in monitor",
                peer.id
            );
        }
    }
    Ok(())
}

/// A fixed maintenance window starts before it ends (a recurring one is
/// checked as it is read).
fn validate_windows(config: &Config) -> anyhow::Result<()> {
    for window in &config.maintenance {
        if let super::MaintenanceTime::Fixed { start, end } = &window.time {
            anyhow::ensure!(
                start < end,
                "maintenance window {:?}: start must be before end",
                window.title
            );
        }
    }
    Ok(())
}

/// What a retention of 0 days is refused with: it would erase every check at
/// each purge, the one just made included.
pub(super) const RETENTION_TOO_SHORT: &str = "retention_days must be at least 1";

/// `[server]` settings that load and do nothing, or something else than what
/// they say. Warnings: a file that loaded before still loads.
fn warn_server_ineffective(server: &super::Server) {
    if let Some(name) = &server.client_ip_header
        && name.parse::<reqwest::header::HeaderName>().is_err()
    {
        tracing::warn!(
            "server.client_ip_header {name:?} is not a header name, ignored: every client \
             behind a proxy shares one rate limit"
        );
    }
    for origin in &server.allowed_origins {
        if !is_origin(origin) {
            tracing::warn!(
                "server.allowed_origins: {origin:?} matches no browser's Origin header \
                 (scheme://host[:port] in lowercase, without a path)"
            );
        }
    }
    for (key, zero) in [
        ("trusted_proxies", server.trusted_proxies == 0),
        ("rate_limit_refill_secs", server.rate_limit_refill_secs == 0),
        ("rate_limit_burst", server.rate_limit_burst == 0),
    ] {
        if zero {
            tracing::warn!("server.{key} = 0 is read as 1");
        }
    }
}

/// Whether a browser could send `value` as its `Origin`: `scheme://host` with
/// an optional port and nothing after it. `*` (any) and `null` count.
fn is_origin(value: &str) -> bool {
    if matches!(value, "*" | "null") {
        return true;
    }
    value.split_once("://").is_some_and(|(scheme, host)| {
        !scheme.is_empty()
            && !host.is_empty()
            && !host.contains(['/', '?', '#', '@'])
            && !value.chars().any(|c| {
                c.is_whitespace() || c.is_control() || c.is_ascii_uppercase() || !c.is_ascii()
            })
    })
}

/// The settings outside `[server]` that load without doing what they say: a
/// pin nothing compares, a window that covers no monitor, a confirmation no
/// peer can give. Warnings, like [`warn_server_ineffective`].
fn warn_ineffective(config: &Config) {
    for (key, threshold) in [
        ("fail_threshold", config.alerts.fail_threshold),
        (
            "channel_fail_threshold",
            config.alerts.channel_fail_threshold,
        ),
    ] {
        if threshold == 0 {
            tracing::warn!("alerts.{key} = 0 is read as 1");
        }
    }
    // It works - a peer may listen for this node under another id - but no
    // peer can watch it under this one, nor name it in a push URL.
    if let Some(health) = &config.health
        && !is_url_safe_id(&health.id)
    {
        tracing::warn!(
            "health.id {:?} should be alphanumeric, '-' or '_': a peer cannot use it as the \
             id it expects this node's heartbeats under",
            health.id
        );
    }
    for monitor in &config.monitors {
        // No certificate is read for it, so none is ever compared.
        if monitor.cert_pin.is_some() && !monitor.checks_cert() {
            tracing::warn!(
                "monitor {}: cert_pin has no effect, this monitor's certificate is not checked \
                 (it takes an https:// target, starttls, or check_cert = true on a tls port)",
                monitor.id
            );
        }
        if monitor.confirm_with_peers == Some(true) && monitor.kind() == Kind::Mqtt {
            tracing::warn!(
                "monitor {}: confirm_with_peers has no effect on an mqtt monitor (the peers \
                 cannot read this node's broker)",
                monitor.id
            );
        }
    }
    for window in &config.maintenance {
        for id in &window.monitors {
            let builtin = [super::CONFIG_MONITOR_ID, super::SELF_MONITOR_ID].contains(&id.as_str());
            if !builtin && config.find_monitor(id).is_none() {
                tracing::warn!(
                    "maintenance window {:?}: {id:?} names no monitor, nothing is muted for it",
                    window.title
                );
            }
        }
    }
}

/// The global tuning keys - the default retention, the summary's idle pause,
/// the database sizing - are checked for sense.
fn validate_tuning(config: &Config) -> anyhow::Result<()> {
    anyhow::ensure!(
        config.alerts.default_retention_days > 0,
        "alerts.default_{RETENTION_TOO_SHORT}"
    );
    anyhow::ensure!(
        config
            .server
            .summary_idle_refresh_secs
            .is_none_or(|secs| (5..=3600).contains(&secs)),
        "server.summary_idle_refresh_secs must be between 5 and 3600"
    );
    if let Some(zone) = &config.server.timezone {
        anyhow::ensure!(
            super::zone_named(zone).is_some(),
            "server.timezone: unknown time zone {zone:?} (an IANA name like \"Europe/Berlin\", \
             or \"system\" for the host's)"
        );
    }
    if let Some(database) = &config.server.database {
        anyhow::ensure!(
            database
                .cache_kib
                .is_none_or(|kib| (64..=1_048_576).contains(&kib)),
            "server.database.cache_kib must be between 64 and 1048576"
        );
        anyhow::ensure!(
            database
                .max_connections
                .is_none_or(|connections| (1..=64).contains(&connections)),
            "server.database.max_connections must be between 1 and 64"
        );
    }
    Ok(())
}

/// Without a token the id alone authorizes /api/push/{id}, and ids are not
/// secrets (a public monitor's id is served on the page and API): anyone
/// could forge heartbeats to mask an outage. So a push monitor names its
/// token, or says in so many words that it does without one - a bare id may
/// be acceptable on a private network, and then it still warns.
fn validate_push_auth(monitor: &super::Monitor) -> anyhow::Result<()> {
    let push = monitor.kind() == Kind::Push;
    anyhow::ensure!(
        push || !monitor.allow_unauthenticated,
        "monitor {}: allow_unauthenticated only applies to push monitors",
        monitor.id
    );
    anyhow::ensure!(
        !(monitor.allow_unauthenticated && monitor.push_token.is_some()),
        "monitor {}: allow_unauthenticated contradicts push_token - keep one",
        monitor.id
    );
    if push && monitor.push_token.is_none() {
        anyhow::ensure!(
            monitor.allow_unauthenticated,
            "monitor {}: a push monitor requires a push_token (its id appears on the \
             status page/API, so the id alone must not authorize heartbeats); set \
             push_token, or allow_unauthenticated = true to accept anyone who can reach \
             /api/push",
            monitor.id
        );
        tracing::warn!(
            "monitor {}: push monitor accepts unauthenticated heartbeats \
             (allow_unauthenticated) - its id appears on the status page/API, so anyone \
             who can reach /api/push can forge them",
            monitor.id
        );
    }
    Ok(())
}

/// A Kuma push URL finds its monitor by the token in its path, the same
/// segment a native push names an id in: so each token must be URL-safe,
/// name one monitor only, and never read as a monitor id or a watched peer's
/// listen id.
fn validate_kuma_push(config: &Config, monitor_ids: &HashSet<&str>) -> anyhow::Result<()> {
    let mut tokens = HashSet::new();
    for monitor in &config.monitors {
        let (super::MonitorKind::Push(push), Some(token)) = (&monitor.spec, &monitor.push_token)
        else {
            continue;
        };
        if !push.kuma_push {
            continue;
        }
        let token = token.as_ref();
        // The messages never quote the token: it is the credential.
        anyhow::ensure!(
            is_url_safe_id(token),
            "monitor {}: a kuma_push push_token must be alphanumeric, '-' or '_' \
             (it is a path segment)",
            monitor.id
        );
        anyhow::ensure!(
            tokens.insert(token),
            "monitor {}: its kuma_push push_token is another kuma_push monitor's too",
            monitor.id
        );
        anyhow::ensure!(
            !monitor_ids.contains(token)
                && !config.peers.iter().any(|peer| peer.listen_id() == token),
            "monitor {}: its kuma_push push_token equals a monitor id or a peer listen_id",
            monitor.id
        );
    }
    Ok(())
}

/// Multi-vantage confirmation needs peers that can actually be asked: a
/// `[health]` section and at least one peer with a `ping_url` (its API origin).
/// A flag that can never confirm anything is a config mistake, not a plan.
/// Without any `ping_token` it cannot either (the peers would refuse to
/// answer), but that only warns: such a config used to load, and a node that
/// stops watching on upgrade is worse than one that confirms nothing.
fn validate_confirm(config: &Config) -> anyhow::Result<()> {
    let confirm_requested = config
        .health
        .as_ref()
        .is_some_and(|health| health.confirm_with_peers)
        || config
            .monitors
            .iter()
            .any(|monitor| monitor.confirm_with_peers == Some(true));
    if confirm_requested {
        anyhow::ensure!(
            config.health.is_some(),
            "confirm_with_peers requires a [health] section"
        );
        anyhow::ensure!(
            config.peers.iter().any(|peer| peer.ping_url.is_some()),
            "confirm_with_peers requires at least one peer with a ping_url \
             (its API origin is where probe requests go)"
        );
        if !config.peers.iter().any(|peer| peer.probe_url().is_some()) {
            tracing::warn!(
                "confirm_with_peers: no peer has both a ping_url and a ping_token, so no peer \
                 can be asked and every down is alerted unconfirmed"
            );
        }
        // A peer's "seen up" turns a down into a local-only one. Over
        // cleartext http anyone on the path can write that answer (and read
        // the token that asks for it), so a peer that confirms must be
        // reached over https - or on this very host, where there is no path.
        for peer in config.peers.iter().filter(|peer| !peer.not_asked) {
            let Some(url) = &peer.ping_url else { continue };
            anyhow::ensure!(
                !is_cleartext_url(url.as_ref()) || is_loopback_url(url.as_ref()),
                "peer {}: confirm_with_peers requires an https ping_url (over http anyone \
                 on the network path can forge the peer's answer and hide an outage); \
                 use https, or turn confirm_with_peers off",
                peer.id
            );
        }
    }
    for monitor in &config.monitors {
        anyhow::ensure!(
            !(monitor.confirm_with_peers == Some(true)
                && matches!(monitor.kind(), Kind::Push | Kind::Exec)),
            "monitor {}: confirm_with_peers needs a network probe (push monitors \
             have no target, and exec checks are local to this host)",
            monitor.id
        );
    }
    Ok(())
}

/// Exec probes are gated on `HORA_EXEC_DIR` (deployment-level consent): a
/// config declaring one without the variable - or with a directory that does
/// not exist - fails at load, not at the first probe.
fn validate_exec(config: &Config) -> anyhow::Result<()> {
    if !config.monitors.iter().any(|m| m.kind() == Kind::Exec) {
        return Ok(());
    }
    let Some(dir) = &config.exec_dir else {
        anyhow::bail!(
            "exec monitors require the HORA_EXEC_DIR environment variable \
             (the directory whose executables they may run)"
        );
    };
    anyhow::ensure!(
        dir.is_dir(),
        "HORA_EXEC_DIR {} is not a directory",
        dir.display()
    );
    Ok(())
}

/// Digest: the cron must parse at load (not at the first missed send), and
/// routes must name real channels, like a monitor's `notify`.
fn validate_digest(config: &Config, channel_names: &Channels<'_>) -> anyhow::Result<()> {
    if let Some(digest) = &config.digest {
        parse_cron(&digest.schedule).map_err(|err| {
            anyhow::anyhow!("digest: invalid schedule {:?}: {err}", digest.schedule)
        })?;
        if let Some(zone) = &digest.timezone {
            anyhow::ensure!(
                super::zone_named(zone).is_some(),
                "digest: unknown timezone {zone:?} (an IANA name like \"Europe/Berlin\", \
                 or \"system\" for the host's)"
            );
        }
        validate_routes("digest", digest.notify.as_deref(), channel_names)?;
    }
    Ok(())
}

/// Validate the notification channels (unique non-empty names; a warning for
/// a disabled one, for having no other, and for a cleartext URL) and return
/// them by name for the route checks.
fn validate_channels(config: &Config) -> anyhow::Result<Channels<'_>> {
    let mut channels = Channels::new();
    for channel in &config.channels {
        anyhow::ensure!(!channel.name().is_empty(), "channel name must not be empty");
        let disabled = channel.disabled_reason();
        anyhow::ensure!(
            channels
                .insert(channel.name(), disabled.is_none())
                .is_none(),
            "duplicate channel name: {}",
            channel.name()
        );
        // Not an error: the other channels still deliver, and the value can
        // be set and the config reloaded while the daemon runs. But never
        // silent - a channel that goes away unnoticed is an outage unheard.
        if let Some(reason) = disabled {
            tracing::warn!("channel {}: {reason}", channel.name());
        }
        if matches!(channel, Channel::Pushover { .. }) {
            validate_pushover(channel.name(), &channel.pushover_options())?;
        }
        // These channels send credentials over the configured URL (in the URL
        // itself, or - for Matrix - in a header); warn on cleartext http.
        let url = match channel {
            Channel::Discord { webhook_url, .. } | Channel::Slack { webhook_url, .. } => {
                Some(webhook_url.as_ref())
            }
            Channel::Webhook { url, .. }
            | Channel::Ntfy { url, .. }
            | Channel::Gotify { url, .. } => Some(url.as_ref()),
            Channel::Matrix { homeserver, .. } => Some(homeserver.as_str()),
            Channel::Telegram { .. }
            | Channel::FreeMobile { .. }
            | Channel::Email { .. }
            | Channel::Pushover { .. } => None,
        };
        if url.is_some_and(is_cleartext_url) {
            tracing::warn!(
                "channel {}: URL uses http:// - credentials are sent in cleartext, use https",
                channel.name()
            );
        }
    }
    if !channels.is_empty() && !channels.values().any(|enabled| *enabled) {
        tracing::warn!("every notification channel is disabled: Hora cannot alert anybody");
    }
    Ok(channels)
}

/// A Pushover channel's own settings, as the API takes them: priorities of
/// -2 to 2, and `retry`/`expire` exactly when one of them is an emergency
/// (2), which Pushover refuses without them.
fn validate_pushover(
    name: &str,
    options: &hora_notify::pushover::PushoverOptions,
) -> anyhow::Result<()> {
    let hora_notify::pushover::PushoverOptions {
        priority,
        recovery_priority,
        sound,
        retry,
        expire,
    } = options;
    let (retry, expire) = (*retry, *expire);
    for (key, value) in [
        ("priority", priority),
        ("recovery_priority", recovery_priority),
    ] {
        anyhow::ensure!(
            value.is_none_or(|value| (-2..=2).contains(&value)),
            "channel {name}: {key} must be between -2 and 2"
        );
    }
    if *priority == Some(2) || *recovery_priority == Some(2) {
        anyhow::ensure!(
            retry.is_some_and(|secs| secs >= 30),
            "channel {name}: priority 2 needs retry (at least 30 seconds)"
        );
        anyhow::ensure!(
            expire.is_some_and(|secs| (1..=10_800).contains(&secs)),
            "channel {name}: priority 2 needs expire (1 to 10800 seconds)"
        );
    } else {
        anyhow::ensure!(
            retry.is_none() && expire.is_none(),
            "channel {name}: retry and expire only apply to priority 2"
        );
    }
    anyhow::ensure!(
        sound.as_deref().is_none_or(|sound| !sound.is_empty()),
        "channel {name}: sound must not be empty (\"none\" is silence)"
    );
    Ok(())
}

/// The `host` labels of the node and of its peers (a monitor's is checked
/// with the monitor), and what each peer may announce for its own.
fn validate_hosts(config: &Config) -> anyhow::Result<()> {
    if let Some(health) = &config.health {
        validate_host_label("health.host", health.host.as_deref())?;
    }
    for peer in &config.peers {
        validate_host_label(&format!("peer {}: host", peer.id), peer.host.as_deref())?;
        validate_accept_maintenance(peer)?;
    }
    Ok(())
}

/// `accept_maintenance_secs` lets a peer mute alerts on this node, so it is
/// only taken from a peer that proves who it is. The announcements ride the
/// heartbeat: the peer must be watched, and its heartbeat authenticated by a
/// `listen_token` - with `allow_unauthenticated` anyone who can reach
/// `/api/push` could declare the maintenance that hides an outage. The
/// bound is the longest window the API plans (7 days): more could never be
/// used, and a typo'd huge value should not read as a plan.
fn validate_accept_maintenance(peer: &super::Peer) -> anyhow::Result<()> {
    let Some(secs) = peer.accept_maintenance_secs else {
        return Ok(());
    };
    anyhow::ensure!(
        secs > 0,
        "peer {}: accept_maintenance_secs must be > 0 (remove the key to ignore the \
         peer's maintenance announcements)",
        peer.id
    );
    anyhow::ensure!(
        secs <= crate::MAX_SILENCE_SECS,
        "peer {}: accept_maintenance_secs must be at most {} (7 days)",
        peer.id,
        crate::MAX_SILENCE_SECS
    );
    anyhow::ensure!(
        !peer.allow_unauthenticated,
        "peer {}: accept_maintenance_secs cannot be combined with allow_unauthenticated \
         (anyone who can reach /api/push could then declare a maintenance that mutes \
         alerts here); set a listen_token",
        peer.id
    );
    anyhow::ensure!(
        peer.is_watched(),
        "peer {}: accept_maintenance_secs needs expect_every_secs (the announcements \
         arrive on the peer's heartbeat)",
        peer.id
    );
    Ok(())
}

/// What a `ping_url` that cannot be pinged is refused with.
pub(super) const BAD_PING_URL: &str = "ping_url must be an http(s) URL with a host";

/// The peer's `ping_url` can be pinged. Checked at load, and never quoted,
/// like `health.heartbeat_url`.
fn validate_ping_url(peer: &super::Peer) -> anyhow::Result<()> {
    let Some(url) = &peer.ping_url else {
        return Ok(());
    };
    anyhow::ensure!(
        is_http_url(url.as_ref()),
        "peer {}: {BAD_PING_URL}",
        peer.id
    );
    // A push token sent over cleartext http to the peer would leak in transit.
    if peer.ping_token.is_some() && is_cleartext_url(url.as_ref()) {
        tracing::warn!(
            "peer {}: ping_url uses http:// - the push token is sent in cleartext, use https",
            peer.id
        );
    }
    Ok(())
}

/// Two peers with one `listen_token` can each speak for the other.
fn warn_shared_listen_tokens(config: &Config) {
    let mut holders: HashMap<&str, &str> = HashMap::new();
    for peer in &config.peers {
        if let Some(token) = &peer.listen_token
            && let Some(other) = holders.insert(token.as_ref(), &peer.id)
        {
            tracing::warn!(
                "peer {}: its listen_token is peer {other}'s too, so each can send the other's \
                 heartbeats and hide that it is down; give each its own",
                peer.id
            );
        }
    }
}

/// Validate the `[health]` section and the `[[peers]]` mesh: peers require a
/// health section; a watched peer's `listen_id` must be URL-safe and clash with
/// neither a monitor nor another peer; and every peer must do something (ping out,
/// be watched, or both).
fn validate_peers(
    config: &Config,
    monitor_ids: &HashSet<&str>,
    channel_names: &Channels<'_>,
) -> anyhow::Result<()> {
    if let Some(health) = &config.health {
        anyhow::ensure!(!health.id.is_empty(), "health.id must not be empty");
        validate_period("health.interval_secs", health.interval_secs)?;
        if let Some(url) = &health.heartbeat_url {
            // Checked at load, not at the first ping an interval later; and
            // without quoting the value, which usually carries a secret path.
            anyhow::ensure!(
                is_http_url(url.as_ref()),
                "health.heartbeat_url must be an http(s) URL with a host"
            );
        }
    }
    anyhow::ensure!(
        config.peers.is_empty() || config.health.is_some(),
        "[[peers]] require a [health] section (it sets this node's id and heartbeat interval)"
    );

    let mut peer_ids: HashSet<&str> = HashSet::new();
    let mut listen_ids: HashSet<&str> = HashSet::new();
    for peer in &config.peers {
        anyhow::ensure!(!peer.id.is_empty(), "peer id must not be empty");
        anyhow::ensure!(
            peer_ids.insert(peer.id.as_str()),
            "duplicate peer id: {}",
            peer.id
        );
        anyhow::ensure!(
            peer.ping_url.is_some() || peer.is_watched(),
            "peer {}: set ping_url (to heartbeat it) and/or expect_every_secs (to watch it)",
            peer.id
        );
        validate_ping_url(peer)?;
        validate_token(
            &format!("peer {}: listen_token", peer.id),
            peer.listen_token.as_ref(),
        )?;
        validate_outbound_token(
            &format!("peer {}: ping_token", peer.id),
            peer.ping_token.as_ref(),
        )?;
        anyhow::ensure!(
            peer.is_watched() || !peer.allow_unauthenticated,
            "peer {}: allow_unauthenticated only applies to a watched peer (expect_every_secs)",
            peer.id
        );
        anyhow::ensure!(
            !(peer.allow_unauthenticated && peer.listen_token.is_some()),
            "peer {}: allow_unauthenticated contradicts listen_token - keep one",
            peer.id
        );
        if let Some(every) = peer.expect_every_secs {
            validate_period(&format!("peer {}: expect_every_secs", peer.id), every)?;
            // Same reasoning as a push monitor's token: peer ids are exposed
            // on the unauthenticated /healthz (witnesses need them), so an
            // unprotected listen id lets anyone forge the peer's heartbeats
            // and hide that it is down.
            if peer.listen_token.is_none() {
                anyhow::ensure!(
                    peer.allow_unauthenticated,
                    "peer {}: a watched peer requires a listen_token (its id appears in \
                     /healthz, so the id alone must not authorize heartbeats); set \
                     listen_token, or allow_unauthenticated = true to accept anyone who \
                     can reach /api/push",
                    peer.id
                );
                tracing::warn!(
                    "peer {}: watched without a listen_token (allow_unauthenticated) - its \
                     id appears in /healthz, so anyone who can reach /api/push can forge \
                     its heartbeats",
                    peer.id
                );
            }
            // The id appears in `/api/push/{id}`, so keep it URL-safe.
            let listen_id = peer.listen_id();
            anyhow::ensure!(
                is_url_safe_id(listen_id),
                "peer {}: listen_id {listen_id:?} must be alphanumeric, '-' or '_'",
                peer.id
            );
            anyhow::ensure!(
                !monitor_ids.contains(listen_id),
                "peer {}: listen_id {listen_id:?} clashes with a monitor id",
                peer.id
            );
            anyhow::ensure!(
                listen_ids.insert(listen_id),
                "peer {}: duplicate listen_id {listen_id:?}",
                peer.id
            );
        }
        validate_routes(
            &format!("peer {}", peer.id),
            peer.notify.as_deref(),
            channel_names,
        )?;
    }
    Ok(())
}
