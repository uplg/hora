//! Per-monitor validation: the fields each probe kind accepts, and the
//! conversion of the flat file table into a typed [`Monitor`].

use crate::config::monitor::{
    DnsSpec, ExecSpec, HttpSpec, IcmpSpec, JqAssert, JsonAssert, KeywordAssert, Monitor,
    MonitorKind, MqttSpec, NumberAssert, PushSchedule, PushSpec, Starttls, TcpSpec,
};
use crate::config::raw::RawMonitor;
use crate::config::{
    DnsRecord, ExpectedStatus, HttpMethod, JqOperator, Kind, Parsed, ReleaseWatch, parse_cron,
    split_host_port,
};

/// Validate one `[[monitors]]` table and turn it into a [`Monitor`]: every
/// check that needs nothing but the monitor itself (targets, kind-specific
/// fields, value shapes) runs here, at deserialization; what needs the rest
/// of the config (unique ids, routes, the dependency graph, `HORA_EXEC_DIR`)
/// runs in [`validate`](super::validate).
///
/// A setting that only another kind understands and that was never refused
/// (an `expected_status` on a tcp monitor, `headers` on a dns one) is dropped
/// with a warning, so files that loaded before still load.
pub(crate) fn monitor_from_raw(mut raw: RawMonitor) -> anyhow::Result<Monitor> {
    // Canonicalize cert pins to lowercase hex so the comparison in
    // `cert::pin_alert` (against the lowercase `sha256_hex`) matches whatever
    // case the operator typed; a malformed pin is rejected below.
    if let Some(pin) = &mut raw.cert_pin {
        pin.make_ascii_lowercase();
    }
    // Domain names are case-insensitive; RDAP servers expect lowercase.
    if let Some(domain) = &mut raw.domain_expiry {
        domain.make_ascii_lowercase();
    }
    anyhow::ensure!(
        matches!(raw.kind, Kind::Push | Kind::Exec | Kind::Mqtt) || !raw.target.is_empty(),
        "monitor {}: target must not be empty",
        raw.id
    );
    super::validate_host_label(&format!("monitor {}: host", raw.id), raw.host.as_deref())?;
    validate_monitor_io(&raw)?;
    warn_ignored(&raw);
    let spec = spec_of(&mut raw)?;
    Ok(Monitor {
        id: raw.id,
        name: raw.name,
        interval_secs: raw.interval_secs,
        timeout_secs: raw.timeout_secs,
        degraded_over_ms: raw.degraded_over_ms,
        slo_latency_ms: raw.slo_latency_ms,
        slo_uptime: raw.slo_uptime,
        slo_window_days: raw.slo_window_days,
        probe_retries: raw.probe_retries,
        fail_threshold: raw.fail_threshold,
        retry_interval_secs: raw.retry_interval_secs,
        repeat_alert_secs: raw.repeat_alert_secs,
        notify: raw.notify,
        check_cert: raw.check_cert,
        retention_days: raw.retention_days,
        group: raw.group,
        host: raw.host,
        depends_on: raw.depends_on,
        public: raw.public,
        public_error_detail: raw.public_error_detail,
        cert_pin: raw.cert_pin,
        domain_expiry: raw.domain_expiry,
        release: raw.release,
        confirm_with_peers: raw.confirm_with_peers,
        push_token: raw.push_token,
        allow_unauthenticated: raw.allow_unauthenticated.unwrap_or(false),
        spec,
    })
}

/// The kind's own settings, moved out of the (validated) raw table.
fn spec_of(raw: &mut RawMonitor) -> anyhow::Result<MonitorKind> {
    let target = std::mem::take(&mut raw.target);
    let dual_stack = raw.dual_stack.unwrap_or(false);
    // Validation already parsed each of these; a `None` here would be a
    // validation gap, reported rather than unwrapped.
    let id = raw.id.clone();
    let compiled = |field: &str| anyhow::anyhow!("monitor {id}: invalid {field}");
    Ok(match raw.kind {
        Kind::Http => MonitorKind::Http(HttpSpec {
            url: reqwest::Url::parse(&target).map_err(|_| compiled("target"))?,
            target,
            expected_status: match raw.expected_status.take() {
                Some(statuses) => Some(
                    ExpectedStatus::from_raw(&statuses).map_err(|_| compiled("expected_status"))?,
                ),
                None => None,
            },
            method: match &raw.method {
                Some(method) => *method.get().ok_or_else(|| compiled("method"))?,
                None => HttpMethod::Get,
            },
            headers: std::mem::take(&mut raw.headers),
            keyword: keyword_of(raw),
            json: json_of(raw)?,
            jq: jq_of(raw)?,
            number: match raw.number_regex.take() {
                Some(regex) => Some(NumberAssert {
                    regex: regex.compiled().ok_or_else(|| compiled("number_regex"))?,
                    min: raw.number_min,
                    max: raw.number_max,
                }),
                None => None,
            },
            max_body_kb: raw.max_body_kb,
            proxy: raw.proxy.take(),
            dual_stack,
            ignore_tls: raw.ignore_tls.unwrap_or(false),
        }),
        Kind::Tcp => MonitorKind::Tcp(TcpSpec {
            target,
            starttls: match raw.starttls.as_deref() {
                Some("smtp") => Some(Starttls::Smtp {
                    ehlo_name: raw.ehlo_name.take(),
                }),
                Some("imap") => Some(Starttls::Imap),
                Some(_) => return Err(compiled("starttls")),
                None => None,
            },
            dual_stack,
        }),
        Kind::Icmp => MonitorKind::Icmp(IcmpSpec { target, dual_stack }),
        Kind::Dns => MonitorKind::Dns(DnsSpec {
            target,
            record: match &raw.dns_record {
                Some(record) => *record.get().ok_or_else(|| compiled("dns_record"))?,
                None => DnsRecord::A,
            },
            expected: raw.dns_expected.take(),
            resolver: match &raw.dns_resolver {
                Some(resolver) => Some(*resolver.get().ok_or_else(|| compiled("dns_resolver"))?),
                None => None,
            },
        }),
        Kind::Push => MonitorKind::Push(PushSpec {
            schedule: match raw.schedule.take() {
                Some(schedule) => Some(PushSchedule {
                    cron: Parsed::<croner::Cron>::new(schedule)
                        .compiled()
                        .ok_or_else(|| compiled("schedule"))?,
                    grace_secs: raw.grace_secs.unwrap_or(DEFAULT_PUSH_GRACE_SECS),
                    timezone: match raw.timezone.take() {
                        Some(zone) => {
                            crate::config::zone_named(&zone).ok_or_else(|| compiled("timezone"))?
                        }
                        None => jiff::tz::TimeZone::UTC,
                    },
                }),
                None => None,
            },
            kuma_push: raw.kuma_push.unwrap_or(false),
        }),
        Kind::Mqtt => MonitorKind::Mqtt(MqttSpec {
            broker: raw.broker.take().ok_or_else(|| compiled("broker"))?,
            topic: raw.topic.take().ok_or_else(|| compiled("topic"))?,
            max_age_secs: raw.max_age_secs,
            keyword: keyword_of(raw),
            json: json_of(raw)?,
            jq: jq_of(raw)?,
            max_body_kb: raw.max_body_kb,
        }),
        Kind::Exec => {
            let mut command = std::mem::take(&mut raw.command).into_iter();
            MonitorKind::Exec(ExecSpec {
                program: command.next().ok_or_else(|| compiled("command"))?,
                args: command.collect(),
            })
        }
    })
}

/// `keyword` / `keyword_invert`, moved out of the raw table.
fn keyword_of(raw: &mut RawMonitor) -> Option<KeywordAssert> {
    raw.keyword.take().map(|text| KeywordAssert {
        text,
        invert: raw.keyword_invert,
    })
}

/// `json_query` / `json_expected`, moved out of the raw table.
fn json_of(raw: &mut RawMonitor) -> anyhow::Result<Option<JsonAssert>> {
    let Some(query) = raw.json_query.take() else {
        return Ok(None);
    };
    Ok(Some(JsonAssert {
        query: query
            .compiled()
            .ok_or_else(|| anyhow::anyhow!("monitor {}: invalid json_query", raw.id))?,
        expected: raw.json_expected.take(),
    }))
}

/// `jq` / `jq_expected` / `jq_operator`, moved out of the raw table.
fn jq_of(raw: &mut RawMonitor) -> anyhow::Result<Option<JqAssert>> {
    let Some(query) = raw.jq.take() else {
        return Ok(None);
    };
    let invalid = |field: &str| anyhow::anyhow!("monitor {}: invalid {field}", raw.id);
    Ok(Some(JqAssert {
        query: query.compiled().ok_or_else(|| invalid("jq"))?,
        expected: raw.jq_expected.take(),
        operator: match &raw.jq_operator {
            Some(operator) => *operator.get().ok_or_else(|| invalid("jq_operator"))?,
            None => JqOperator::Eq,
        },
    }))
}

/// How late a scheduled push may arrive by default: 30 minutes.
const DEFAULT_PUSH_GRACE_SECS: u64 = 1800;

/// Warn about the settings of another kind that were always accepted and
/// ignored: the typed monitor has no place for them, so they are dropped.
fn warn_ignored(raw: &RawMonitor) {
    let ignored = [
        (
            "expected_status",
            raw.kind != Kind::Http && raw.expected_status.is_some(),
        ),
        ("headers", raw.kind != Kind::Http && !raw.headers.is_empty()),
        (
            "max_body_kb",
            !matches!(raw.kind, Kind::Http | Kind::Mqtt) && raw.max_body_kb.is_some(),
        ),
        (
            "keyword_invert",
            raw.keyword.is_none() && raw.keyword_invert,
        ),
        (
            "json_expected",
            raw.json_query.is_none() && raw.json_expected.is_some(),
        ),
    ];
    for (field, set) in ignored {
        if set {
            tracing::warn!(
                "monitor {}: {field} has no effect on this monitor (kind = \"{}\"), ignored",
                raw.id,
                raw.kind.as_str()
            );
        }
    }
}

/// MQTT monitors: a `broker` and a concrete `topic` instead of a `target`
/// (the broker's existence is checked with the rest of the config); the
/// MQTT-only keys are refused on every other kind.
fn validate_mqtt_io(monitor: &RawMonitor) -> anyhow::Result<()> {
    anyhow::ensure!(
        monitor.target.is_empty(),
        "monitor {}: mqtt monitors take a `broker` and a `topic`, not a `target`",
        monitor.id
    );
    anyhow::ensure!(
        monitor.broker.as_ref().is_some_and(|name| !name.is_empty()),
        "monitor {}: mqtt monitors need a `broker`",
        monitor.id
    );
    anyhow::ensure!(
        monitor.topic.as_ref().is_some_and(|topic| !topic.is_empty()
            && topic.len() <= 65535
            && !topic.contains(['#', '+', '\0'])),
        "monitor {}: mqtt monitors need a concrete `topic` (no + or # wildcards)",
        monitor.id
    );
    if let Some(secs) = monitor.max_age_secs {
        super::validate_period(&format!("monitor {} max_age_secs", monitor.id), secs)?;
    }
    Ok(())
}

/// Exec monitors: a `command` argv instead of a `target`, with `command[0]`
/// a bare file name - resolution happens strictly inside `HORA_EXEC_DIR`, so
/// a path here is either a mistake or an escape attempt.
fn validate_exec_io(monitor: &RawMonitor) -> anyhow::Result<()> {
    anyhow::ensure!(
        monitor.target.is_empty(),
        "monitor {}: exec monitors take a `command`, not a `target`",
        monitor.id
    );
    let Some(name) = monitor.command.first() else {
        anyhow::bail!(
            "monitor {}: exec monitors need a non-empty `command` array",
            monitor.id
        );
    };
    anyhow::ensure!(
        !name.is_empty()
            && !name.contains('/')
            && !name.contains('\\')
            && name != "."
            && name != "..",
        "monitor {}: command[0] must be a bare file name inside HORA_EXEC_DIR",
        monitor.id
    );
    Ok(())
}

/// Validate a monitor's target, latency thresholds and headers.
fn validate_monitor_io(monitor: &RawMonitor) -> anyhow::Result<()> {
    // Parse the target now, so a typo fails at load instead of at probe time.
    match monitor.kind {
        Kind::Http => anyhow::ensure!(
            reqwest::Url::parse(&monitor.target)
                .is_ok_and(|url| matches!(url.scheme(), "http" | "https")),
            "monitor {}: target must be an http(s) URL",
            monitor.id
        ),
        Kind::Tcp => anyhow::ensure!(
            split_host_port(&monitor.target).is_some_and(|(_host, port)| port != 0),
            "monitor {}: tcp target must be host:port, the port 1 to 65535 (an IPv6 address in brackets: [::1]:80)",
            monitor.id
        ),
        Kind::Icmp => {
            // A stray `:port` is a common mistake; an IPv6 literal parses as an IP
            // and is exempt, so its colons are fine.
            let has_port = monitor.target.parse::<std::net::IpAddr>().is_err()
                && split_host_port(&monitor.target).is_some();
            anyhow::ensure!(
                !monitor.target.contains("://")
                    && !monitor.target.contains('/')
                    && !monitor.target.chars().any(char::is_whitespace)
                    && !has_port,
                "monitor {}: icmp target must be a bare host or IP (no scheme, path, or port)",
                monitor.id
            );
        }
        Kind::Push => {}
        Kind::Mqtt => validate_mqtt_io(monitor)?,
        Kind::Exec => validate_exec_io(monitor)?,
        Kind::Dns => validate_dns_io(monitor)?,
    }
    anyhow::ensure!(
        monitor.kind == Kind::Mqtt
            || (monitor.broker.is_none()
                && monitor.topic.is_none()
                && monitor.max_age_secs.is_none()),
        "monitor {}: broker/topic/max_age_secs require an mqtt monitor",
        monitor.id
    );
    anyhow::ensure!(
        monitor.kind == Kind::Exec || monitor.command.is_empty(),
        "monitor {}: `command` requires kind = \"exec\"",
        monitor.id
    );
    // A negative latency threshold would mark every check degraded/breached.
    for (label, value) in [
        ("degraded_over_ms", monitor.degraded_over_ms),
        ("slo_latency_ms", monitor.slo_latency_ms),
    ] {
        if let Some(ms) = value {
            anyhow::ensure!(ms > 0, "monitor {}: {label} must be > 0", monitor.id);
        }
    }
    // Each retry can cost a full timeout; an unbounded count would let one
    // tick outlive several intervals.
    anyhow::ensure!(
        monitor.probe_retries.is_none_or(|retries| retries <= 5),
        "monitor {}: probe_retries must be at most 5",
        monitor.id
    );
    anyhow::ensure!(
        monitor.max_body_kb != Some(0),
        "monitor {}: max_body_kb must be > 0",
        monitor.id
    );
    // A threshold of 0 would read as "never wait", and confirm nothing.
    anyhow::ensure!(
        monitor.fail_threshold != Some(0),
        "monitor {}: fail_threshold must be at least 1",
        monitor.id
    );
    validate_retry_interval(monitor)?;
    validate_http_request(monitor)?;
    // Catch header typos / CR-LF injection at load rather than at send time.
    for (name, value) in &monitor.headers {
        anyhow::ensure!(
            reqwest::header::HeaderName::from_bytes(name.as_bytes()).is_ok(),
            "monitor {}: invalid header name {name:?}",
            monitor.id
        );
        anyhow::ensure!(
            reqwest::header::HeaderValue::from_bytes(value.as_ref().as_bytes()).is_ok(),
            "monitor {}: invalid value for header {name:?}",
            monitor.id
        );
    }
    validate_body_assertions(monitor)?;
    if let Some(proxy) = &monitor.proxy {
        reqwest::Proxy::all(proxy)
            .map_err(|err| anyhow::anyhow!("monitor {}: invalid proxy: {err}", monitor.id))?;
    }
    anyhow::ensure!(
        monitor.kind == Kind::Dns
            || (monitor.dns_record.is_none()
                && monitor.dns_expected.is_none()
                && monitor.dns_resolver.is_none()),
        "monitor {}: dns_record/dns_expected/dns_resolver require a dns monitor",
        monitor.id
    );
    validate_starttls(monitor)?;
    // A malformed pin (wrong length, non-hex) can never match the observed
    // fingerprint, which silently disables pinning after one spurious alert.
    validate_pins(monitor)?;
    if monitor.dual_stack.unwrap_or(false) {
        validate_dual_stack(monitor)?;
    }
    validate_schedule_and_slo(monitor)?;
    Ok(())
}

/// `retry_interval_secs`: a push monitor has no check to run again (its
/// heartbeats are judged as they come), and a retry slower than the
/// interval would only delay the confirmation it is for.
fn validate_retry_interval(monitor: &RawMonitor) -> anyhow::Result<()> {
    let Some(secs) = monitor.retry_interval_secs else {
        return Ok(());
    };
    // A new key has no file to keep loading: said at once, not ignored.
    anyhow::ensure!(
        monitor.kind != Kind::Push,
        "monitor {}: retry_interval_secs does not apply to a push monitor",
        monitor.id
    );
    anyhow::ensure!(
        secs > 0,
        "monitor {}: retry_interval_secs must be > 0",
        monitor.id
    );
    anyhow::ensure!(
        secs <= monitor.interval_secs,
        "monitor {}: retry_interval_secs must not exceed interval_secs",
        monitor.id
    );
    Ok(())
}

/// Validate what an HTTP monitor sends and accepts: the `expected_status`
/// entries, `ignore_tls` on an http monitor only, and a `method` that suits
/// the assertions.
fn validate_http_request(monitor: &RawMonitor) -> anyhow::Result<()> {
    if let Some(statuses) = &monitor.expected_status
        && let Err(err) = ExpectedStatus::from_raw(statuses)
    {
        anyhow::bail!("monitor {}: {err}", monitor.id);
    }
    // A new key has no file to keep loading: on another kind it is a
    // mistake, said at once rather than ignored with a warning.
    anyhow::ensure!(
        monitor.kind == Kind::Http || monitor.ignore_tls.is_none(),
        "monitor {}: ignore_tls requires an http monitor",
        monitor.id
    );
    // reqwest gives the proxy hop the same TLS setup as the target: through
    // an https proxy, its certificate - and the credentials sent to it -
    // would go unverified too.
    let is_https = |url: &str| {
        url.get(..8)
            .is_some_and(|scheme| scheme.eq_ignore_ascii_case("https://"))
    };
    let https_proxy = monitor.proxy.as_deref().is_some_and(is_https);
    anyhow::ensure!(
        !(monitor.ignore_tls == Some(true) && https_proxy),
        "monitor {}: ignore_tls cannot go through an https proxy (its certificate would \
         not be verified either)",
        monitor.id
    );
    // The certificate is read by a TLS dial of its own, which cannot tunnel
    // through a TLS proxy (see `crate::tunnel`).
    if https_proxy
        && monitor.check_cert != Some(false)
        && (monitor.check_cert == Some(true) || is_https(&monitor.target))
    {
        tracing::warn!(
            "monitor {}: the certificate cannot be read through an https:// proxy, so its \
             expiry (and cert_pin) will not be watched; use an http:// or socks5:// proxy, \
             or set check_cert = false",
            monitor.id
        );
    }
    let Some(method) = &monitor.method else {
        return Ok(());
    };
    anyhow::ensure!(
        monitor.kind == Kind::Http,
        "monitor {}: method requires an http monitor",
        monitor.id
    );
    if let Some(err) = method.error() {
        anyhow::bail!("monitor {}: {err}", monitor.id);
    }
    // The answer to a HEAD has no body: an assertion on it would fail on
    // every check, and the monitor would be down for good.
    let asserts_body = monitor.keyword.is_some()
        || monitor.json_query.is_some()
        || monitor.jq.is_some()
        || monitor.number_regex.is_some();
    anyhow::ensure!(
        method.get() != Some(&HttpMethod::Head) || !asserts_body,
        "monitor {}: method = \"HEAD\" gets no response body, so keyword / json_query / \
         jq / number_regex could never pass: use \"GET\" or drop the assertion",
        monitor.id
    );
    Ok(())
}

/// Validate the body assertions: the `JSONPath`, the jq expression and the
/// number regex must compile, the jq options need an expression, and the
/// number bounds only make sense with a regex to extract the number and in
/// min <= max order.
fn validate_body_assertions(monitor: &RawMonitor) -> anyhow::Result<()> {
    // keyword / json_query / jq read an MQTT payload as they read an http body.
    if monitor.kind == Kind::Mqtt {
        anyhow::ensure!(
            monitor.number_regex.is_none() && monitor.proxy.is_none(),
            "monitor {}: number_regex/proxy require an http monitor",
            monitor.id
        );
    } else {
        anyhow::ensure!(
            monitor.kind == Kind::Http
                || (monitor.keyword.is_none()
                    && monitor.json_query.is_none()
                    && monitor.number_regex.is_none()
                    && monitor.proxy.is_none()),
            "monitor {}: keyword/json_query/number_regex/proxy require an http monitor",
            monitor.id
        );
    }
    if let Some(err) = monitor.json_query.as_ref().and_then(Parsed::error) {
        anyhow::bail!("monitor {}: invalid json_query: {err}", monitor.id);
    }
    anyhow::ensure!(
        matches!(monitor.kind, Kind::Http | Kind::Mqtt) || monitor.jq.is_none(),
        "monitor {}: jq requires an http or mqtt monitor",
        monitor.id
    );
    if let Some(err) = monitor.jq.as_ref().and_then(Parsed::error) {
        anyhow::bail!("monitor {}: invalid jq: {err}", monitor.id);
    }
    if let Some(err) = monitor.jq_operator.as_ref().and_then(Parsed::error) {
        anyhow::bail!("monitor {}: {err}", monitor.id);
    }
    // New keys: without an expression to compare they are a mistake, said
    // at once rather than ignored with a warning.
    anyhow::ensure!(
        monitor.jq.is_some() || (monitor.jq_expected.is_none() && monitor.jq_operator.is_none()),
        "monitor {}: jq_expected/jq_operator require jq",
        monitor.id
    );
    if let Some(pattern) = &monitor.number_regex {
        if let Some(err) = pattern.error() {
            anyhow::bail!("monitor {}: invalid number_regex: {err}", monitor.id);
        }
    } else {
        anyhow::ensure!(
            monitor.number_min.is_none() && monitor.number_max.is_none(),
            "monitor {}: number_min/number_max require number_regex",
            monitor.id
        );
    }
    if let (Some(min), Some(max)) = (monitor.number_min, monitor.number_max) {
        anyhow::ensure!(
            min <= max,
            "monitor {}: number_min {min} exceeds number_max {max}",
            monitor.id
        );
    }
    Ok(())
}

/// STARTTLS is the certificate watcher's business: it only makes sense on a
/// tcp monitor (the protocols it speaks live on host:port targets), and only
/// for the protocols the negotiation implements.
fn validate_starttls(monitor: &RawMonitor) -> anyhow::Result<()> {
    if let Some(name) = &monitor.ehlo_name {
        anyhow::ensure!(
            monitor.starttls.as_deref() == Some("smtp"),
            "monitor {}: ehlo_name requires starttls = \"smtp\"",
            monitor.id
        );
        anyhow::ensure!(
            valid_ehlo_name(name),
            "monitor {}: ehlo_name must be a fully qualified domain or an address literal like [192.0.2.1]",
            monitor.id
        );
    }
    let Some(mode) = &monitor.starttls else {
        return Ok(());
    };
    anyhow::ensure!(
        monitor.kind == Kind::Tcp,
        "monitor {}: starttls requires a tcp monitor",
        monitor.id
    );
    anyhow::ensure!(
        matches!(mode.as_str(), "smtp" | "imap"),
        "monitor {}: starttls must be \"smtp\" or \"imap\"",
        monitor.id
    );
    Ok(())
}

/// RFC 5321 `Domain` (at least two LDH labels) or `address-literal`
/// (`[IPv4]` / `[IPv6:…]`). A bare single label is what MX servers reject.
fn valid_ehlo_name(name: &str) -> bool {
    if let Some(literal) = name.strip_prefix('[').and_then(|n| n.strip_suffix(']')) {
        return match literal.strip_prefix("IPv6:") {
            Some(v6) => v6.parse::<std::net::Ipv6Addr>().is_ok(),
            None => literal.parse::<std::net::Ipv4Addr>().is_ok(),
        };
    }
    let labels: Vec<&str> = name.trim_end_matches('.').split('.').collect();
    labels.len() >= 2
        && labels.iter().all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

/// Validate the identity assertions: the certificate pin and the RDAP domain.
fn validate_pins(monitor: &RawMonitor) -> anyhow::Result<()> {
    if let Some(pin) = &monitor.cert_pin {
        anyhow::ensure!(
            pin.len() == 64 && pin.bytes().all(|b| b.is_ascii_hexdigit()),
            "monitor {}: cert_pin must be 64 hex chars (SHA-256 of the leaf public key)",
            monitor.id
        );
    }
    // A bare registrable name ("example.com"): an URL or a path would query
    // RDAP for garbage, and a name without a dot is a TLD, not a domain.
    if let Some(domain) = &monitor.domain_expiry {
        anyhow::ensure!(
            domain.contains('.')
                && !domain.contains('/')
                && !domain.contains(':')
                && !domain.contains(char::is_whitespace),
            "monitor {}: domain_expiry must be a bare domain name like \"example.com\"",
            monitor.id
        );
    }
    if let Some(release) = &monitor.release {
        validate_release(&monitor.id, release)?;
    }
    Ok(())
}

/// A release watch names one project (`owner/repo` on GitHub, the
/// repository's address on a Gitea or Forgejo instance), and says where the
/// running version comes from in exactly one way.
fn validate_release(id: &str, release: &ReleaseWatch) -> anyhow::Result<()> {
    let forges = [&release.github, &release.gitea, &release.forgejo];
    anyhow::ensure!(
        forges.iter().filter(|forge| forge.is_some()).count() == 1,
        "monitor {id}: release needs exactly one of `github`, `gitea` and `forgejo`"
    );
    if release.upstream().is_none() {
        if release.github.is_some() {
            anyhow::bail!("monitor {id}: release.github must be \"owner/repo\"");
        }
        let key = if release.gitea.is_some() {
            "gitea"
        } else {
            "forgejo"
        };
        anyhow::bail!(
            "monitor {id}: release.{key} must be the repository's address, \"https://host/owner/repo\""
        );
    }
    anyhow::ensure!(
        release.current.is_some() != release.current_url.is_some(),
        "monitor {id}: release needs exactly one of `current` and `current_url`"
    );
    if let Some(current) = &release.current {
        anyhow::ensure!(
            !current.trim().is_empty(),
            "monitor {id}: release.current is empty"
        );
    }
    if let Some(url) = &release.current_url {
        anyhow::ensure!(
            url.starts_with("http://") || url.starts_with("https://"),
            "monitor {id}: release.current_url must be an http(s) URL"
        );
    }
    if let Some(query) = &release.current_query {
        anyhow::ensure!(
            release.current_url.is_some(),
            "monitor {id}: release.current_query needs release.current_url"
        );
        if let Some(err) = query.error() {
            anyhow::bail!("monitor {id}: invalid release.current_query: {err}");
        }
    }
    Ok(())
}

/// `dual_stack` needs a probe that can be steered per address family: an
/// active kind, no proxy in the way, and a hostname target (an IP literal has
/// a single family by construction). Runs after the per-kind target checks,
/// so the target is already known to be well-shaped.
fn validate_dual_stack(monitor: &RawMonitor) -> anyhow::Result<()> {
    anyhow::ensure!(
        matches!(monitor.kind, Kind::Http | Kind::Tcp | Kind::Icmp),
        "monitor {}: dual_stack requires an http, tcp or icmp monitor",
        monitor.id
    );
    anyhow::ensure!(
        monitor.proxy.is_none(),
        "monitor {}: dual_stack cannot go through a proxy (only the proxy hop's family would be tested)",
        monitor.id
    );
    let host = match monitor.kind {
        Kind::Http => reqwest::Url::parse(&monitor.target)
            .ok()
            .and_then(|url| url.host_str().map(str::to_owned)),
        Kind::Tcp => split_host_port(&monitor.target).map(|(host, _port)| host.to_owned()),
        _ => Some(monitor.target.clone()),
    };
    // URL hosts carry an IPv6 literal in brackets (split_host_port strips them).
    let host = host.unwrap_or_default();
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    anyhow::ensure!(
        bare.parse::<std::net::IpAddr>().is_err(),
        "monitor {}: dual_stack requires a hostname target (an IP literal has a single address family)",
        monitor.id
    );
    Ok(())
}

/// Validate the push `schedule`/`grace_secs` pair and the availability SLO
/// fields. The cron expression is parsed here so a typo fails at load, not at
/// the first missed heartbeat.
fn validate_schedule_and_slo(monitor: &RawMonitor) -> anyhow::Result<()> {
    if let Some(schedule) = &monitor.schedule {
        anyhow::ensure!(
            monitor.kind == Kind::Push,
            "monitor {}: schedule requires a push monitor",
            monitor.id
        );
        parse_cron(schedule).map_err(|err| {
            anyhow::anyhow!(
                "monitor {}: invalid schedule {schedule:?}: {err}",
                monitor.id
            )
        })?;
    }
    // The token is the credential of the Kuma URL: without one the monitor
    // has nothing to be found by.
    anyhow::ensure!(
        monitor.kuma_push != Some(true)
            || (monitor.kind == Kind::Push && monitor.push_token.is_some()),
        "monitor {}: kuma_push requires a push monitor with a push_token",
        monitor.id
    );
    anyhow::ensure!(
        monitor.schedule.is_some() || monitor.grace_secs.is_none(),
        "monitor {}: grace_secs requires a schedule",
        monitor.id
    );
    anyhow::ensure!(
        monitor.schedule.is_some() || monitor.timezone.is_none(),
        "monitor {}: timezone requires a schedule",
        monitor.id
    );
    if let Some(zone) = &monitor.timezone {
        anyhow::ensure!(
            crate::config::zone_named(zone).is_some(),
            "monitor {}: unknown timezone {zone:?} (an IANA name like \"Europe/Berlin\", \
             or \"system\" for the host's)",
            monitor.id
        );
    }
    if let Some(window) = monitor.slo_window_days {
        anyhow::ensure!(
            window > 0,
            "monitor {}: slo_window_days must be > 0",
            monitor.id
        );
        anyhow::ensure!(
            monitor.slo_uptime.is_some(),
            "monitor {}: slo_window_days requires slo_uptime",
            monitor.id
        );
    }
    Ok(())
}

/// The DNS-specific half of [`validate_monitor_io`]: target shape, record
/// type, resolver address.
fn validate_dns_io(monitor: &RawMonitor) -> anyhow::Result<()> {
    anyhow::ensure!(
        !monitor.target.is_empty()
            && !monitor.target.contains("://")
            && !monitor.target.chars().any(char::is_whitespace),
        "monitor {}: dns target must be a hostname (no scheme or whitespace)",
        monitor.id
    );
    if let Some(err) = monitor.dns_record.as_ref().and_then(Parsed::error) {
        anyhow::bail!("monitor {}: {err}", monitor.id);
    }
    if let Some(err) = monitor.dns_resolver.as_ref().and_then(Parsed::error) {
        anyhow::bail!("monitor {}: dns_resolver {err}", monitor.id);
    }
    Ok(())
}
