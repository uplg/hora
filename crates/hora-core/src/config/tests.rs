use super::env::capture::captured_warnings;
use super::env::{ExpandWarning, expand_env};
use super::raw::default_timeout;
use super::*;

fn parse(toml_src: &str) -> Config {
    toml::from_str(toml_src).expect("valid config")
}

/// The whole loader (deserialization, which validates each monitor, then the
/// cross-checks), as `hora check` runs it.
fn load(toml_src: &str) -> anyhow::Result<Config> {
    super::parse(toml_src)
}

fn http_spec(monitor: &Monitor) -> &HttpSpec {
    match &monitor.spec {
        MonitorKind::Http(spec) => spec,
        other => panic!("not an http monitor: {other:?}"),
    }
}

fn dns_spec(monitor: &Monitor) -> &DnsSpec {
    match &monitor.spec {
        MonitorKind::Dns(spec) => spec,
        other => panic!("not a dns monitor: {other:?}"),
    }
}

#[test]
fn ad_hoc_monitor_carries_only_kind_and_target() {
    let monitor = Monitor::ad_hoc(Kind::Tcp, "db.example.com:5432".to_owned()).unwrap();
    assert_eq!(monitor.kind(), Kind::Tcp);
    assert_eq!(monitor.target(), "db.example.com:5432");
    // Defaults the probe path relies on.
    assert_eq!(monitor.timeout_secs, default_timeout());
    // No anti-flap retry for a one-shot: the honest first result.
    assert_eq!(monitor.probe_retries(), 0);
    assert!(!monitor.dual_stack());
    assert!(monitor.confirm_with_peers.is_none());
    // An https ad-hoc monitor opts into the cert check like a real one.
    let https = Monitor::ad_hoc(Kind::Http, "https://example.com".to_owned()).unwrap();
    assert!(https.checks_cert());
}

const MINIMAL: &str = r#"
        [page]
        [server]
        [[monitors]]
        id = "web"
        name = "Web"
        target = "https://example.com"
        interval_secs = 60
    "#;

#[test]
fn applies_defaults() {
    let config = parse(MINIMAL);
    assert_eq!(config.page.history_days, 90);
    assert_eq!(config.server.bind, "127.0.0.1:8787");
    assert_eq!(config.alerts.fail_threshold, 3);
    assert_eq!(config.alerts.cert_expiry_days, 14);
    assert_eq!(config.alerts.default_retention_days, 90);

    let monitor = &config.monitors[0];
    assert_eq!(monitor.kind(), Kind::Http);
    assert_eq!(monitor.timeout_secs, 10);
    assert_eq!(monitor.retention_days(90), 90);
}

#[test]
fn cert_checking_auto_detects_https() {
    let config = parse(MINIMAL);
    assert!(config.monitors[0].checks_cert());

    let plain = parse(
        r#"
            [page]
            [server]
            [[monitors]]
            id = "tcp"
            name = "DB"
            kind = "tcp"
            target = "db:5432"
            interval_secs = 60
        "#,
    );
    assert!(!plain.monitors[0].checks_cert());
}

#[test]
fn respects_overrides() {
    let config = parse(
        r#"
            [page]
            [server]
            [[monitors]]
            id = "web"
            name = "Web"
            target = "https://example.com"
            interval_secs = 60
            check_cert = false
            retention_days = 7
        "#,
    );
    assert!(!config.monitors[0].checks_cert());
    assert_eq!(config.monitors[0].retention_days(90), 7);
}

#[test]
fn parses_custom_headers() {
    let config = parse(
        r#"
            [page]
            [server]
            [[monitors]]
            id = "x"
            name = "X"
            target = "https://crates.io"
            interval_secs = 60
            headers = { Accept = "text/html", "X-Token" = "abc", "X-Site" = "Café" }
        "#,
    );
    let headers = &http_spec(&config.monitors[0]).headers;
    assert_eq!(headers.get("Accept").map(AsRef::as_ref), Some("text/html"));
    assert_eq!(headers.get("X-Token").map(AsRef::as_ref), Some("abc"));
    // UTF-8 in a value loads (http 1.6 would refuse it as a `&str`)...
    assert_eq!(headers.get("X-Site").map(AsRef::as_ref), Some("Café"));
    // ...a line break does not.
    let error = load(
        r#"
            [page]
            [server]
            [[monitors]]
            id = "x"
            name = "X"
            target = "https://crates.io"
            interval_secs = 60
            headers = { "X-Token" = "abc\r\nX-Injected: 1" }
        "#,
    )
    .unwrap_err();
    assert!(
        format!("{error:#}").contains("invalid value for header"),
        "{error:#}"
    );
}

#[test]
fn rejects_duplicate_ids() {
    let error = load(
        r#"
            [page]
            [server]
            [[monitors]]
            id = "dup"
            name = "One"
            target = "https://a.example"
            interval_secs = 60
            [[monitors]]
            id = "dup"
            name = "Two"
            target = "https://b.example"
            interval_secs = 60
        "#,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("duplicate monitor id"), "got: {error}");
}

#[test]
fn rejects_zero_timeout() {
    let error = load(
        r#"
            [page]
            [server]
            [[monitors]]
            id = "x"
            name = "X"
            target = "https://example.com"
            interval_secs = 60
            timeout_secs = 0
        "#,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("timeout_secs"), "got: {error}");
}

#[test]
fn channel_debug_redacts_secrets() {
    let telegram = Channel::Telegram {
        name: "ops".to_owned(),
        token: Secret("supersecret".to_owned()),
        chat_id: "42".to_owned(),
    };
    let shown = format!("{telegram:?}");
    assert!(!shown.contains("supersecret"), "token leaked: {shown}");
    assert!(shown.contains("<redacted>"));
    assert!(shown.contains("ops") && shown.contains("42"));

    let discord = Channel::Discord {
        name: "web".to_owned(),
        webhook_url: Secret("https://discord.com/api/webhooks/123/supersecret".to_owned()),
    };
    let shown = format!("{discord:?}");
    assert!(!shown.contains("supersecret"), "webhook leaked: {shown}");
    assert!(shown.contains("<redacted>"));
}

#[test]
fn parses_http_assertions() {
    let config = parse(
        r#"
            [page]
            [server]
            [[monitors]]
            id = "api"
            name = "API"
            target = "https://example.com/health"
            interval_secs = 60
            keyword = "operational"
            json_query = "$.status"
            json_expected = "ok"
            number_regex = 'ships">(\d+)<'
            number_min = 1
            number_max = 500
        "#,
    );
    let monitor = http_spec(&config.monitors[0]);
    assert_eq!(
        monitor
            .keyword
            .as_ref()
            .map(|keyword| keyword.text.as_str()),
        Some("operational")
    );
    let json = monitor.json.as_ref().expect("json assertion");
    assert_eq!(json.query.raw(), "$.status");
    assert_eq!(json.expected.as_deref(), Some("ok"));
    let number = monitor.number.as_ref().expect("number assertion");
    assert_eq!(number.regex.raw(), r#"ships">(\d+)<"#);
    assert_eq!(number.min, Some(1));
    assert_eq!(number.max, Some(500));
    validate(&config).expect("valid assertions");
}

#[test]
fn rejects_invalid_number_regex() {
    let error = load(
        r#"
            [page]
            [server]
            [[monitors]]
            id = "api"
            name = "API"
            target = "https://example.com"
            interval_secs = 60
            number_regex = "ships (["
        "#,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("invalid number_regex"), "got: {error}");
}

#[test]
fn rejects_number_bounds_without_regex() {
    let error = load(
        r#"
            [page]
            [server]
            [[monitors]]
            id = "api"
            name = "API"
            target = "https://example.com"
            interval_secs = 60
            number_min = 1
        "#,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("require number_regex"), "got: {error}");
}

#[test]
fn rejects_inverted_number_bounds() {
    let error = load(
        r#"
            [page]
            [server]
            [[monitors]]
            id = "api"
            name = "API"
            target = "https://example.com"
            interval_secs = 60
            number_regex = '(\d+)'
            number_min = 10
            number_max = 5
        "#,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("exceeds number_max"), "got: {error}");
}

#[test]
fn rejects_assertions_on_tcp() {
    let error = load(
        r#"
            [page]
            [server]
            [[monitors]]
            id = "db"
            name = "DB"
            kind = "tcp"
            target = "db:5432"
            interval_secs = 60
            keyword = "nope"
        "#,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("require an http monitor"), "got: {error}");
}

#[test]
fn rejects_invalid_json_query() {
    let error = load(
        r#"
            [page]
            [server]
            [[monitors]]
            id = "api"
            name = "API"
            target = "https://example.com"
            interval_secs = 60
            json_query = "not a path"
        "#,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("invalid json_query"), "got: {error}");
}

#[test]
fn parses_push_monitor_without_target() {
    let config = parse(
        r#"
            [page]
            [server]
            [[monitors]]
            id = "cron"
            name = "Nightly backup"
            kind = "push"
            interval_secs = 90000
            push_token = "a-long-enough-push-token"
        "#,
    );
    assert_eq!(config.monitors[0].kind(), Kind::Push);
    assert_eq!(config.monitors[0].target(), "");
    assert_eq!(
        config.monitors[0].push_token.as_ref().map(AsRef::as_ref),
        Some("a-long-enough-push-token")
    );
    validate(&config).expect("push monitor valid without target");
}

#[test]
fn rejects_empty_target_on_http() {
    let error = load(
        r#"
            [page]
            [server]
            [[monitors]]
            id = "x"
            name = "X"
            interval_secs = 60
        "#,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("target must not be empty"), "got: {error}");
}

#[test]
fn parses_and_validates_proxy() {
    let config = parse(
        r#"
            [page]
            [server]
            [[monitors]]
            id = "via"
            name = "Via"
            target = "https://example.com"
            interval_secs = 60
            proxy = "socks5://127.0.0.1:9050"
        "#,
    );
    assert_eq!(config.monitors[0].proxy(), Some("socks5://127.0.0.1:9050"));
    validate(&config).expect("valid proxy");
}

#[test]
fn rejects_proxy_on_tcp() {
    let error = load(
        r#"
            [page]
            [server]
            [[monitors]]
            id = "db"
            name = "DB"
            kind = "tcp"
            target = "db:5432"
            interval_secs = 60
            proxy = "http://127.0.0.1:8080"
        "#,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("require an http monitor"), "got: {error}");
}

#[test]
fn dual_stack_validation() {
    let base = |body: &str| {
        format!(
            r#"
                [page]
                [server]
                [[monitors]]
                id = "x"
                name = "X"
                interval_secs = 60
                dual_stack = true
                {body}
            "#
        )
    };

    // Hostname targets pass for the three active kinds.
    for body in [
        "target = \"https://example.com\"",
        "kind = \"tcp\"\ntarget = \"db.example.com:5432\"",
        "kind = \"icmp\"\ntarget = \"gw.example.com\"",
    ] {
        load(&base(body)).expect("hostname target valid");
    }

    // An IP literal has a single family - rejected, brackets included.
    for body in [
        "target = \"https://192.0.2.1/health\"",
        "target = \"https://[2001:db8::1]/health\"",
        "kind = \"tcp\"\ntarget = \"192.0.2.1:5432\"",
        "kind = \"icmp\"\ntarget = \"2001:db8::1\"",
    ] {
        let error = load(&base(body)).unwrap_err().to_string();
        assert!(error.contains("requires a hostname"), "got: {error}");
    }

    // Wrong kind, and proxy combination.
    let error = load(&base("kind = \"dns\"\ntarget = \"example.com\""))
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("requires an http, tcp or icmp monitor"),
        "got: {error}"
    );
    let error = load(&base(
        "target = \"https://example.com\"\nproxy = \"http://127.0.0.1:8080\"",
    ))
    .unwrap_err()
    .to_string();
    assert!(error.contains("cannot go through a proxy"), "got: {error}");
}

#[test]
fn ignore_tls_is_an_http_opt_in() {
    let base = |body: &str| {
        format!(
            r#"
                [page]
                [server]
                [[monitors]]
                id = "x"
                name = "X"
                interval_secs = 60
                {body}
            "#
        )
    };

    // Off unless said; with the pin and the expiry watch, and dual-stack.
    let config = load(&base("target = \"https://router.example\"")).unwrap();
    assert!(!http_spec(&config.monitors[0]).ignore_tls);
    for body in [
        "target = \"https://192.0.2.10:8443/\"\nignore_tls = true",
        "target = \"https://192.0.2.10/\"\nignore_tls = true\ncheck_cert = true\n\
         cert_pin = \"0000000000000000000000000000000000000000000000000000000000000000\"",
        "target = \"https://router.example\"\nignore_tls = true\ndual_stack = true",
        "target = \"https://router.example\"\nignore_tls = true\n\
         proxy = \"socks5://127.0.0.1:1080\"",
    ] {
        let config = load(&base(body)).expect(body);
        assert!(config.monitors[0].ignore_tls(), "{body}");
    }

    // Another kind: refused, not ignored.
    let error = load(&base(
        "kind = \"tcp\"\ntarget = \"192.0.2.10:443\"\nignore_tls = true",
    ))
    .unwrap_err()
    .to_string();
    assert!(
        error.contains("ignore_tls requires an http monitor"),
        "got: {error}"
    );
    // Through an https proxy the proxy's certificate would go unverified too.
    let error = load(&base(
        "target = \"https://192.0.2.10/\"\nignore_tls = true\n\
         proxy = \"HTTPS://proxy.example:3128\"",
    ))
    .unwrap_err()
    .to_string();
    assert!(error.contains("https proxy"), "got: {error}");
    load(&base(
        "target = \"https://192.0.2.10/\"\nignore_tls = false\n\
         proxy = \"https://proxy.example:3128\"",
    ))
    .expect("ignore_tls = false through an https proxy");
}

#[test]
fn maintenance_window_mutes_selected_monitor() {
    let config = parse(
        r#"
            [page]
            [server]
            [[maintenance]]
            title = "DB upgrade"
            start = "2026-06-08T00:00:00Z"
            end = "2026-06-08T02:00:00Z"
            monitors = ["db"]
            [[monitors]]
            id = "db"
            name = "DB"
            kind = "tcp"
            target = "db:5432"
            interval_secs = 60
        "#,
    );
    let parse_dt = |s: &str| s.parse::<jiff::Timestamp>().unwrap();
    let schedule = crate::planned::Schedule::merged(&config, &[], 0, i64::MAX);
    assert!(schedule.in_maintenance("db", parse_dt("2026-06-08T01:00:00Z")));
    // Outside the window, or a monitor not listed.
    assert!(!schedule.in_maintenance("db", parse_dt("2026-06-08T03:00:00Z")));
    assert!(!schedule.in_maintenance("web", parse_dt("2026-06-08T01:00:00Z")));
    validate(&config).expect("valid maintenance");
}

/// A two-node mesh as its owner writes it: this node on `yuki`, its peer on
/// `frank`, one service on each host. `peer_extra` and `monitor_extra` are
/// spliced into the peer and into the first monitor.
fn host_config(health_extra: &str, peer_extra: &str, monitor_extra: &str) -> String {
    format!(
        r#"
            [page]
            [server]
            [health]
            id = "hora-yuki"
            {health_extra}
            [[peers]]
            id = "hora-frank"
            name = "Frank"
            expect_every_secs = 120
            {peer_extra}
            [[monitors]]
            id = "mail"
            name = "Mail"
            kind = "tcp"
            target = "mail.example.com:25"
            interval_secs = 60
            {monitor_extra}
        "#
    )
}

#[test]
fn host_labels_are_optional_short_and_printable() {
    let token = "listen_token = \"a-long-enough-listen-token\"";
    // Unset everywhere: nothing changes.
    let bare = parse(&host_config("", token, ""));
    assert_eq!(bare.own_host(), None);
    assert_eq!(bare.peers[0].host, None);
    assert_eq!(bare.monitors[0].host, None);
    assert!(!bare.knows_host("frank"));

    let labelled = parse(&host_config(
        "host = \"yuki\"",
        &format!("{token}\nhost = \"frank\""),
        "host = \"frank\"",
    ));
    assert_eq!(labelled.own_host(), Some("yuki"));
    assert_eq!(labelled.peers[0].host.as_deref(), Some("frank"));
    assert_eq!(labelled.monitors[0].host.as_deref(), Some("frank"));
    assert!(labelled.knows_host("frank") && labelled.knows_host("yuki"));
    assert!(!labelled.knows_host("Frank"), "labels compare exactly");

    // Empty, padded, with a control character, or longer than a name.
    let long = format!("host = \"{}\"", "h".repeat(65));
    for bad in [
        "host = \"\"",
        "host = \" frank\"",
        "host = \"fr\\tank\"",
        &long,
    ] {
        for (health, peer, monitor) in [(bad, "", ""), ("", bad, ""), ("", "", bad)] {
            let error = load(&host_config(health, &format!("{token}\n{peer}"), monitor))
                .expect_err("refused")
                .to_string();
            assert!(error.contains("host"), "{bad}: {error}");
        }
    }
}

#[test]
fn accepting_a_peers_maintenance_is_bounded_and_needs_its_token() {
    let token = "listen_token = \"a-long-enough-listen-token\"";
    // Absent: its announcements are ignored.
    let ignoring = parse(&host_config("", token, ""));
    assert_eq!(ignoring.peers[0].accepted_maintenance_secs(), None);

    let trusting = parse(&host_config(
        "",
        &format!("{token}\naccept_maintenance_secs = 900"),
        "",
    ));
    assert_eq!(trusting.peers[0].accepted_maintenance_secs(), Some(900));

    let refused = |peer: &str| {
        load(&host_config("", peer, ""))
            .expect_err("refused")
            .to_string()
    };
    // Zero is not "off": the key is removed for that.
    let error = refused(&format!("{token}\naccept_maintenance_secs = 0"));
    assert!(
        error.contains("accept_maintenance_secs must be > 0"),
        "{error}"
    );
    // More than the longest window anyone can plan.
    let error = refused(&format!("{token}\naccept_maintenance_secs = 604801"));
    assert!(error.contains("at most 604800"), "{error}");
    // A heartbeat anyone can forge must not be able to declare maintenance.
    let error = refused("allow_unauthenticated = true\naccept_maintenance_secs = 900");
    assert!(
        error.contains("cannot be combined with allow_unauthenticated"),
        "{error}"
    );
    // The announcements ride the heartbeat this node expects from the peer.
    let error = load(
        r#"
            [page]
            [server]
            [health]
            id = "hora-yuki"
            [[peers]]
            id = "hora-frank"
            name = "Frank"
            ping_url = "https://frank.example.com/api/push/hora-yuki"
            accept_maintenance_secs = 900
        "#,
    )
    .expect_err("refused")
    .to_string();
    assert!(error.contains("needs expect_every_secs"), "{error}");
}

#[test]
fn rejects_inverted_maintenance_window() {
    let error = load(
        r#"
            [page]
            [server]
            [[maintenance]]
            start = "2026-06-08T02:00:00Z"
            end = "2026-06-08T00:00:00Z"
        "#,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("start must be before end"), "got: {error}");
}

/// The spellings chrono loaded keep loading; a date without its offset
/// never did, and says why.
#[test]
fn config_dates_keep_their_looser_spellings() {
    let config = parse(
        r#"
            [page]
            [server]
            [[maintenance]]
            start = "2026-06-08 00:00:00 UTC"
            end = "2026-06-08T04:00:00 +02:00"
            [[incidents]]
            title = "Investigating"
            at = " 2026-06-07T12:00:00Z "
        "#,
    );
    let MaintenanceTime::Fixed { start, end } = config.maintenance[0].time else {
        panic!("a fixed window");
    };
    assert_eq!(start.as_second(), 1_780_876_800);
    assert_eq!(end.as_second(), 1_780_884_000);
    assert_eq!(
        config.incidents[0].at.map(jiff::Timestamp::as_second),
        Some(1_780_833_600)
    );
    let error = load(
        r#"
            [page]
            [server]
            [[maintenance]]
            start = "2026-06-08T00:00:00"
            end = "2026-06-08T02:00:00Z"
        "#,
    )
    .unwrap_err();
    let error = format!("{error:#}");
    assert!(
        error.contains("RFC 3339 date-time with its offset"),
        "{error}"
    );
}

#[test]
fn parses_incidents() {
    let config = parse(
        r#"
            [page]
            [server]
            [[incidents]]
            title = "Investigating elevated latency"
            body = "We are looking into it."
            severity = "warning"
            at = "2026-06-07T12:00:00Z"
        "#,
    );
    assert_eq!(config.incidents.len(), 1);
    assert_eq!(config.incidents[0].severity, Severity::Warning);
    assert!(config.incidents[0].at.is_some());
}

#[test]
fn rejects_non_url_safe_id() {
    let error = load(
        r#"
            [page]
            [server]
            [[monitors]]
            id = "a/b"
            name = "X"
            target = "https://example.com"
            interval_secs = 60
        "#,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("alphanumeric"), "got: {error}");
}

#[test]
fn secret_is_redacted_in_debug() {
    assert_eq!(
        format!("{:?}", Secret("supersecret".to_owned())),
        "<redacted>"
    );
    assert_eq!(format!("{:?}", Secret(String::new())), "<unset>");
}

#[test]
fn monitor_debug_redacts_url_credentials() {
    let config = parse(
        r#"
            [page]
            [server]
            [[monitors]]
            id = "web"
            name = "Web"
            target = "https://user:s3cret@example.com/health"
            interval_secs = 60
            proxy = "socks5://puser:ppass@proxy.internal:1080"
        "#,
    );
    let dump = format!("{:?}", config.monitors[0]);
    // Credentials gone, hosts kept (so logs stay useful).
    assert!(!dump.contains("s3cret"), "target password leaked: {dump}");
    assert!(!dump.contains("ppass"), "proxy password leaked: {dump}");
    assert!(!dump.contains("puser"), "proxy username leaked: {dump}");
    assert!(dump.contains("example.com"), "target host lost: {dump}");
    assert!(dump.contains("proxy.internal"), "proxy host lost: {dump}");
}

#[test]
fn monitor_debug_redacts_query_secrets() {
    let mut monitor = Monitor::ad_hoc(
        Kind::Http,
        "https://api.example.com/health?api_key=s3cret&verbose=1".to_owned(),
    )
    .unwrap();
    // The ad-hoc name is the target; a configured one is not.
    monitor.name = "API".to_owned();
    let dump = format!("{monitor:?}");
    assert!(!dump.contains("s3cret"), "query secret leaked: {dump}");
    // Keys stay, so the log still says *what* was sent.
    assert!(dump.contains("api_key=***&verbose=***"), "{dump}");
    // Strings that are not URLs (a tcp host:port) are untouched.
    let tcp = Monitor::ad_hoc(Kind::Tcp, "db.example.com:5432".to_owned()).unwrap();
    assert!(format!("{tcp:?}").contains("db.example.com:5432"));

    // The release watch's version endpoint is redacted the same way.
    monitor.release = Some(ReleaseWatch {
        github: Some("a/b".to_owned()),
        gitea: None,
        forgejo: None,
        current: None,
        current_url: Some("https://x.example/version?token=s3cret".to_owned()),
        current_query: Some(Parsed::new("$.version")),
    });
    let dump = format!("{monitor:?}");
    assert!(!dump.contains("s3cret"), "query secret leaked: {dump}");
    assert!(
        dump.contains("token=***") && dump.contains("$.version"),
        "{dump}"
    );
}

#[test]
fn channel_debug_shows_routing_fields() {
    // The derived Debug keeps the non-secret fields readable and every
    // credential redacted, for each variant shape.
    let email = Channel::Email {
        name: "mail".to_owned(),
        host: "smtp.example.com".to_owned(),
        port: 587,
        username: "bot".to_owned(),
        password: Secret("pa55word".to_owned()),
        from: "a@example.com".to_owned(),
        to: "b@example.com".to_owned(),
        implicit_tls: false,
    };
    let ntfy = Channel::Ntfy {
        name: "push".to_owned(),
        url: Secret("https://ntfy.sh/s3cret-topic".to_owned()),
        token: Some(Secret("tk_s3cret".to_owned())),
    };
    let dump = format!("{email:?} {ntfy:?}");
    assert!(
        !dump.contains("pa55word") && !dump.contains("s3cret"),
        "{dump}"
    );
    assert!(dump.contains("smtp.example.com") && dump.contains("b@example.com"));
}

/// A fixed environment for the expansion tests, which must not touch the
/// process's: `SET` holds a value, `EMPTY` is set to nothing, `BYTES` is not
/// Unicode, and nothing else exists.
fn test_env(name: &str) -> Result<String, std::env::VarError> {
    match name {
        "SET" => Ok("value".to_owned()),
        "EMPTY" => Ok(String::new()),
        "BYTES" => Err(std::env::VarError::NotUnicode("\u{fffd}".into())),
        _ => Err(std::env::VarError::NotPresent),
    }
}

/// [`super::parse`] against [`test_env`], with what it warned about.
fn load_with_test_env(toml_src: &str) -> (anyhow::Result<Config>, Vec<String>) {
    captured_warnings(|| super::parse_with_env(toml_src, None, &test_env))
}

/// `input` expanded against [`test_env`], with what could not be resolved.
fn expand(input: &str) -> (String, Vec<ExpandWarning>) {
    let mut warnings = Vec::new();
    let expanded = expand_env(input, &test_env, &mut warnings);
    (expanded, warnings)
}

/// `input` expanded, for a reference that resolves without a warning.
fn expanded(input: &str) -> String {
    let (expanded, warnings) = expand(input);
    assert!(warnings.is_empty(), "{input}: {warnings:?}");
    expanded
}

#[test]
fn expand_env_dollar_escape() {
    // `$$` is a literal `$`, so `$${id}` is a literal `${id}` (no env lookup).
    assert_eq!(expanded("$${id}"), "${id}");
    assert_eq!(expanded("a$$b"), "a$b");
    // A lone `$` and an unclosed `${` stay as written.
    assert_eq!(expanded("5$ ${SET"), "5$ ${SET");
}

#[test]
fn expand_env_substitutes_and_falls_back() {
    assert_eq!(expanded("a-${SET}-b"), "a-value-b");
    // The fallback stands in for an unset variable, and for an empty one.
    assert_eq!(expanded("${SET:-other}"), "value");
    assert_eq!(expanded("${MISSING:-other}"), "other");
    assert_eq!(expanded("${EMPTY:-other}"), "other");
    // An empty fallback is how a value says it is optional: no warning.
    assert_eq!(expanded("[${MISSING:-}]"), "[]");
    // The fallback is literal text: a `$` or a `:-` in it means nothing.
    assert_eq!(expanded("${MISSING:-a$$b:-c}"), "a$$b:-c");
    // A variable set to nothing is set: that is the operator's word.
    assert_eq!(expanded("${EMPTY}"), "");
}

/// Nothing in the expansion fails a load: what cannot be resolved expands to
/// nothing (as on 0.11) or stays as written, and is reported.
#[test]
fn expand_env_warns_about_what_it_cannot_resolve() {
    // Unset without a fallback: nothing, and a warning that names it.
    let (text, warnings) = expand("a-${MISSING}-b");
    assert_eq!(text, "a--b");
    assert_eq!(warnings, [ExpandWarning::Unset("MISSING".into())]);
    assert_eq!(
        warnings[0].to_string(),
        "environment variable MISSING is not set (write ${MISSING:-} if it is optional, \
         or ${MISSING:-fallback} for a default)"
    );
    // Not Unicode: its own message, fallback or not.
    for input in ["${BYTES}", "${BYTES:-x}"] {
        let (text, warnings) = expand(input);
        assert_eq!(text, "", "{input}");
        assert_eq!(warnings, [ExpandWarning::NotUnicode("BYTES".into())]);
        assert_eq!(
            warnings[0].to_string(),
            "environment variable BYTES is not valid Unicode"
        );
    }
    // Not a name: nothing is looked up, the text stays.
    for input in ["${}", "${not a var}", "${SET:?needed}", "${1ST}", "${:-x}"] {
        let (text, warnings) = expand(input);
        assert_eq!(text, input);
        assert!(
            matches!(warnings[..], [ExpandWarning::NotAName(_)]),
            "{input}"
        );
    }
    assert_eq!(
        expand("${not a var}").1[0].to_string(),
        "${not a var} does not name an environment variable (letters, digits and '_', \
         as ${NAME} or ${NAME:-fallback}): left as written; write $${ for a literal ${"
    );
    // A fallback that its own `}` would cut short: the reference stays (the
    // text after its first `}` was never part of it).
    let (text, warnings) = expand("${MISSING:-${SET}}");
    assert_eq!(text, "${MISSING:-${SET}}");
    assert_eq!(warnings, [ExpandWarning::FallbackBrace("MISSING".into())]);
    let (text, warnings) = expand(r#"${SET:-{"k":1}}"#);
    assert_eq!(text, r#"${SET:-{"k":1}}"#);
    // The message names the variable and never quotes the fallback.
    assert_eq!(
        warnings[0].to_string(),
        "the fallback of ${SET:-...} must not contain '{' or '}' (the first '}' ends \
         the reference): left as written, set SET instead"
    );
    // Every reference of a value is reported, and the rest still expands.
    let (text, warnings) = expand("${MISSING}/${SET}/${OTHER}");
    assert_eq!(text, "/value/");
    assert_eq!(warnings.len(), 2);
}

/// The defect this answers: a typo in a variable's name emptied the secret
/// and the channel went away with a warning that named neither the key nor
/// the channel. The load still succeeds - the config can be fixed and
/// reloaded while the daemon runs - but both are now said.
#[test]
fn an_unset_variable_warns_with_its_key_and_disables_the_channel_loudly() {
    const DISABLED: &str = "channel phone: token is empty, the channel is disabled until it is set";
    let config = |token: &str| {
        format!(
            r#"
            [page]
            [server]
            [[channels]]
            name = "ops"
            type = "discord"
            webhook_url = "https://discord.example/hook"
            [[channels]]
            name = "phone"
            type = "gotify"
            url = "https://gotify.example"
            token = "{token}"
        "#
        )
    };

    let (loaded, warnings) = load_with_test_env(&config("${GOTFY_TOKEN}"));
    let loaded = loaded.expect("an unset variable does not fail the load");
    assert_eq!(
        warnings,
        [
            "channels[1].token: environment variable GOTFY_TOKEN is not set (write \
             ${GOTFY_TOKEN:-} if it is optional, or ${GOTFY_TOKEN:-fallback} for a default)",
            DISABLED,
        ]
    );
    // The other channel keeps working; the empty one is known as disabled.
    assert!(loaded.channels[0].is_configured());
    assert!(!loaded.channels[1].is_configured());
    assert_eq!(loaded.channels[1].empty_required_field(), Some("token"));

    let (loaded, warnings) = load_with_test_env(&config("${BYTES}"));
    assert!(loaded.is_ok());
    assert_eq!(
        warnings,
        [
            "channels[1].token: environment variable BYTES is not valid Unicode",
            DISABLED,
        ]
    );

    // "Optional" on a field the channel cannot do without, a variable set to
    // nothing, an empty string: no variable to name, the channel still is.
    for token in ["${GOTFY_TOKEN:-}", "${EMPTY}", ""] {
        let (loaded, warnings) = load_with_test_env(&config(token));
        assert!(loaded.is_ok(), "{token}");
        assert_eq!(warnings, [DISABLED], "{token}");
    }

    // Set: nothing to say.
    let (loaded, warnings) = load_with_test_env(&config("${SET}"));
    assert!(loaded.expect("loads").channels[1].is_configured());
    assert!(warnings.is_empty(), "{warnings:?}");
}

#[test]
fn every_channel_type_names_its_empty_required_field() {
    let cases = [
        ("telegram", "token = \"t\"\nchat_id = \"\"", "chat_id"),
        ("discord", "webhook_url = \"\"", "webhook_url"),
        ("slack", "webhook_url = \"\"", "webhook_url"),
        ("webhook", "url = \"\"", "url"),
        (
            "matrix",
            "homeserver = \"https://m.example\"\ntoken = \"\"\nroom_id = \"!r:m\"",
            "token",
        ),
        ("freemobile", "user = \"1\"\npass = \"\"", "pass"),
        (
            "email",
            "host = \"smtp.example\"\nfrom = \"\"\nto = \"a@example.com\"",
            "from",
        ),
        ("ntfy", "url = \"\"", "url"),
        (
            "gotify",
            "url = \"https://g.example\"\ntoken = \"\"",
            "token",
        ),
        ("pushover", "token = \"t\"\nuser = \"\"", "user"),
    ];
    for (kind, fields, empty) in cases {
        let toml =
            format!("[page]\n[server]\n[[channels]]\nname = \"c\"\ntype = \"{kind}\"\n{fields}\n");
        let (loaded, mut warnings) = captured_warnings(|| load(&toml));
        let loaded = loaded.expect("an empty secret does not fail the load");
        assert!(!loaded.channels[0].is_configured(), "{kind}");
        // Being the only one, it leaves Hora mute: said as well.
        assert!(
            warnings
                .pop()
                .is_some_and(|all| all.contains("cannot alert anybody")),
            "{kind}"
        );
        assert_eq!(
            warnings,
            [format!(
                "channel c: {empty} is empty, the channel is disabled until it is set"
            )],
            "{kind}"
        );
    }
    // What a channel may do without stays optional, and says nothing: a
    // public ntfy topic, an SMTP relay without authentication.
    for toml in [
        "[page]\n[server]\n[[channels]]\nname = \"c\"\ntype = \"ntfy\"\n\
         url = \"https://ntfy.sh/topic\"\ntoken = \"\"\n",
        "[page]\n[server]\n[[channels]]\nname = \"c\"\ntype = \"email\"\n\
         host = \"smtp.example\"\nfrom = \"a@example.com\"\nto = \"b@example.com\"\n",
    ] {
        let (loaded, warnings) = captured_warnings(|| load(toml));
        assert!(loaded.expect("loads").channels[0].is_configured());
        assert!(warnings.is_empty(), "{warnings:?}");
    }
}

#[test]
fn env_expansion_only_touches_string_values() {
    // Expansion runs on the parsed document, so a `${VAR}` inside a comment
    // is never looked up or hydrated (raw-text expansion used to splice
    // values - and unset-variable warnings - into commented-out examples).
    let toml = r#"
            [page]
            [server]
            # auth_token = "${HORA_SURELY_UNSET_COMMENTED_EXAMPLE}"
            [[monitors]]
            id = "x"
            name = "$${literal}"
            target = "https://example.com"
            interval_secs = 60
        "#;
    let config = super::parse(toml).expect("a commented ${VAR} must not affect parsing");
    // `$$` in a real string value still unescapes to a literal `$`.
    assert_eq!(config.monitors[0].name, "${literal}");
}

#[test]
fn rejects_negative_latency_threshold() {
    let error = load(
        r#"
            [page]
            [server]
            [[monitors]]
            id = "x"
            name = "X"
            target = "https://example.com"
            interval_secs = 60
            degraded_over_ms = -1
        "#,
    )
    .unwrap_err()
    .to_string();
    assert!(
        error.contains("degraded_over_ms must be > 0"),
        "got: {error}"
    );
}

#[test]
fn rejects_malformed_http_target() {
    let error = load(
        r#"
            [page]
            [server]
            [[monitors]]
            id = "x"
            name = "X"
            target = "https//example.com"
            interval_secs = 60
        "#,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("http(s) URL"), "got: {error}");
}

#[test]
fn parses_named_channels_and_routing() {
    let config = parse(
        r#"
            [page]
            [server]
            client_ip_header = "cf-connecting-ip"

            [[channels]]
            name = "ops"
            type = "telegram"
            token = "t"
            chat_id = "42"

            [[channels]]
            name = "web-discord"
            type = "discord"
            webhook_url = "https://discord.com/api/webhooks/1/a"

            [[channels]]
            name = "alerts-discord"
            type = "discord"
            webhook_url = "https://discord.com/api/webhooks/2/b"

            [[monitors]]
            id = "web"
            name = "Web"
            target = "https://example.com"
            interval_secs = 60
            notify = ["web-discord", "ops"]
        "#,
    );
    assert_eq!(
        config.server.client_ip_header.as_deref(),
        Some("cf-connecting-ip")
    );
    // Two channels share the discord type, routed independently by name.
    assert_eq!(config.channels.len(), 3);
    assert_eq!(config.channels[1].name(), "web-discord");
    assert_eq!(config.channels[2].name(), "alerts-discord");
    let notify = config.monitors[0].notify.as_ref().expect("notify set");
    assert_eq!(notify, &["web-discord", "ops"]);
    validate(&config).expect("valid config");
}

#[test]
fn parses_matrix_and_freemobile_channels() {
    let config = parse(
        r#"
            [page]
            [server]

            [[channels]]
            name = "ops-matrix"
            type = "matrix"
            homeserver = "https://matrix.example.org"
            token = "syt_secret"
            room_id = "!room:matrix.example.org"

            [[channels]]
            name = "oncall-sms"
            type = "freemobile"
            user = "12345678"
            pass = "apikey"
        "#,
    );
    assert_eq!(config.channels.len(), 2);
    assert_eq!(config.channels[0].name(), "ops-matrix");
    assert_eq!(config.channels[1].name(), "oncall-sms");
    validate(&config).expect("valid");
    // Neither secret may surface through Debug.
    let dump = format!("{:?}", config.channels);
    assert!(!dump.contains("syt_secret"), "matrix token leaked: {dump}");
    assert!(!dump.contains("apikey"), "freemobile pass leaked: {dump}");
}

#[test]
fn alert_on_degraded_defaults_off_and_parses() {
    let off = parse("[page]\n[server]\n");
    assert!(!off.alerts.alert_on_degraded);

    let on = parse("[page]\n[server]\n[alerts]\nalert_on_degraded = true\n");
    assert!(on.alerts.alert_on_degraded);
}

#[test]
fn parses_email_channel_with_default_port() {
    let config = parse(
        r#"
            [page]
            [server]
            [[channels]]
            name = "mail"
            type = "email"
            host = "smtp.example.com"
            username = "u"
            password = "${SMTP_PASSWORD}"
            from = "Hora <hora@example.com>"
            to = "ops@example.com"
        "#,
    );
    match &config.channels[0] {
        Channel::Email {
            host, port, from, ..
        } => {
            assert_eq!(host, "smtp.example.com");
            assert_eq!(*port, 587);
            assert_eq!(from, "Hora <hora@example.com>");
        }
        other => panic!("expected email channel, got {other:?}"),
    }
    validate(&config).expect("valid email channel");
}

#[test]
fn rejects_duplicate_channel_names() {
    let error = load(
        r#"
            [page]
            [server]
            [[channels]]
            name = "dup"
            type = "discord"
            webhook_url = "https://x/1"
            [[channels]]
            name = "dup"
            type = "slack"
            webhook_url = "https://y/2"
        "#,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("duplicate channel name"), "got: {error}");
}

#[test]
fn exec_monitors_are_gated_and_confined() {
    let base = r#"
            [page]
            [server]
            [[monitors]]
            id = "raid"
            name = "RAID"
            kind = "exec"
            {body}
            interval_secs = 300
        "#;
    let dir = Some(std::env::temp_dir());

    // No HORA_EXEC_DIR: rejected however valid the rest is.
    let toml = base.replace("{body}", r#"command = ["check_raid"]"#);
    let err = super::parse_with_exec_dir(&toml, None)
        .unwrap_err()
        .to_string();
    assert!(err.contains("HORA_EXEC_DIR"), "{err}");

    // A directory that does not exist: rejected at load.
    let err = super::parse_with_exec_dir(
        &toml,
        Some(std::path::PathBuf::from("/nonexistent-hora-exec")),
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("not a directory"), "{err}");

    // With the gate set, the same config is valid.
    super::parse_with_exec_dir(&toml, dir.clone()).expect("valid exec monitor");

    // An empty command, a path in command[0], or a target: all rejected.
    for (body, expect) in [
        ("command = []", "non-empty"),
        (r#"command = ["../sh"]"#, "bare file name"),
        (r#"command = ["sub/dir"]"#, "bare file name"),
        (
            "command = [\"x\"]\n            target = \"https://e.com\"",
            "not a `target`",
        ),
    ] {
        let toml = base.replace("{body}", body);
        let err = super::parse_with_exec_dir(&toml, dir.clone())
            .unwrap_err()
            .to_string();
        assert!(err.contains(expect), "{body}: {err}");
    }

    // `command` on a non-exec monitor is a mistake, not decoration.
    let err = super::parse_with_exec_dir(
        r#"
            [page]
            [server]
            [[monitors]]
            id = "web"
            name = "Web"
            target = "https://example.com"
            command = ["check_http"]
            interval_secs = 60
        "#,
        dir,
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("requires kind"), "{err}");
}

#[test]
fn confirm_with_peers_requires_health_and_a_probeable_peer() {
    // Global flag without [health]: rejected.
    let err = super::parse(
        r#"
            [page]
            [server]
            [[monitors]]
            id = "web"
            name = "Web"
            target = "https://example.com"
            interval_secs = 60
            confirm_with_peers = true
        "#,
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("[health]"), "{err}");

    // [health] flag but no peer with a ping_url: rejected.
    let err = super::parse(
        r#"
            [page]
            [server]
            [health]
            id = "hora-a"
            confirm_with_peers = true
            [[peers]]
            id = "hora-b"
            name = "B"
            expect_every_secs = 60
            listen_token = "a-long-enough-listen-token"
        "#,
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("ping_url"), "{err}");

    // A push monitor cannot opt in (nothing to probe).
    let err = super::parse(
        r#"
            [page]
            [server]
            [health]
            id = "hora-a"
            [[peers]]
            id = "hora-b"
            name = "B"
            ping_url = "https://b.example/api/push/hora-a"
            [[monitors]]
            id = "beat"
            name = "Beat"
            kind = "push"
            allow_unauthenticated = true
            interval_secs = 60
            confirm_with_peers = true
        "#,
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("push"), "{err}");

    // The healthy shape parses, and probe_url derives from ping_url's origin.
    let config = super::parse(
        r#"
            [page]
            [server]
            [health]
            id = "hora-a"
            confirm_with_peers = true
            [[peers]]
            id = "hora-b"
            name = "B"
            ping_url = "https://b.example:8443/api/push/hora-a"
            ping_token = "tok"
            [[monitors]]
            id = "web"
            name = "Web"
            target = "https://example.com"
            interval_secs = 60
        "#,
    )
    .expect("valid");
    assert_eq!(
        config.peers[0].probe_url().as_deref(),
        Some("https://b.example:8443/api/peer/probe")
    );
}

#[test]
fn cron_keeps_the_3x_shorthand_steps() {
    // croner 4 rejects these by default; configs written for earlier
    // releases must keep loading.
    for pattern in ["5/5 * * * *", "/10 * * * *", "0 8 * * 1", "*/15 * * * *"] {
        assert!(super::parse_cron(pattern).is_ok(), "{pattern}");
    }
    assert!(super::parse_cron("61 * * * *").is_err());
    let from = crate::clock::CronTime(0);
    let next = super::parse_cron("5/5 * * * *")
        .expect("valid")
        .find_next_occurrence(&from, false)
        .expect("next");
    assert_eq!(next.0, 300);
}

/// Found by the `schedule` fuzz target: a field that lists nothing (a stray
/// comma) made a schedule whose next run was searched for up to the year
/// 5000 - eleven seconds of a scheduler thread, on each tick of the push
/// monitor that carries it. croner 5.0.2 refuses it, beside a value too.
#[test]
fn cron_refuses_a_field_that_lists_nothing() {
    for pattern in [
        ", * * * *",
        ", * ? * *",
        "* , * * *",
        ", * * * * *",
        ",5 * * * *",
        "5, * * * *",
        "1,,2 * * * *",
        "0 0 , * *",
        "0 0 * * ,",
    ] {
        assert!(super::parse_cron(pattern).is_err(), "{pattern}");
    }
    let from = crate::clock::CronTime(0);
    for pattern in [
        "0 3 * * *",
        "30 0 3 * * *",
        "0 0 L * *",
        "0 0 * * 1#2",
        "0 8 * * MON-FRI",
        "@daily",
    ] {
        let cron = super::parse_cron(pattern).expect(pattern);
        assert!(cron.find_next_occurrence(&from, false).is_ok(), "{pattern}");
    }
    let err = super::parse(
        r#"
            [page]
            [server]
            [[monitors]]
            id = "backup"
            name = "Backup"
            kind = "push"
            interval_secs = 60
            allow_unauthenticated = true
            schedule = ", 3 * * *"
        "#,
    )
    .unwrap_err();
    let err = format!("{err:#}");
    assert!(
        err.contains("monitor backup: invalid schedule") && err.contains("Empty field"),
        "{err}"
    );
}

#[test]
fn digest_validates_schedule_and_routes() {
    let base = r#"
            [page]
            [server]
            [[channels]]
            name = "ops"
            type = "slack"
            webhook_url = "https://x/1"
            [digest]
            {digest}
        "#;

    // The default schedule is Monday 08:00 UTC; routes must exist.
    let config = super::parse(&base.replace("{digest}", "")).expect("valid digest");
    assert_eq!(config.digest.as_ref().unwrap().schedule, "0 8 * * 1");

    let err = super::parse(&base.replace("{digest}", "schedule = \"not cron\""))
        .unwrap_err()
        .to_string();
    assert!(err.contains("invalid schedule"), "{err}");

    // Its cron is read in UTC, or in the zone it names.
    assert_eq!(
        config.digest.as_ref().unwrap().zone(),
        jiff::tz::TimeZone::UTC
    );
    let local = super::parse(&base.replace("{digest}", "timezone = \"Europe/Berlin\""))
        .expect("valid digest");
    assert_eq!(
        local.digest.as_ref().unwrap().zone().iana_name(),
        Some("Europe/Berlin")
    );
    let err = super::parse(&base.replace("{digest}", "timezone = \"Europe/Atlantis\""))
        .unwrap_err()
        .to_string();
    assert!(err.contains("digest: unknown timezone"), "{err}");

    let err = super::parse(&base.replace("{digest}", "notify = [\"typo\"]"))
        .unwrap_err()
        .to_string();
    assert!(err.contains("unknown channel"), "{err}");
}

#[test]
fn rejects_notify_unknown_channel() {
    let error = load(
        r#"
            [page]
            [server]
            [[channels]]
            name = "ops"
            type = "slack"
            webhook_url = "https://x/1"
            [[monitors]]
            id = "web"
            name = "Web"
            target = "https://example.com"
            interval_secs = 60
            notify = ["typo"]
        "#,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("unknown channel"), "got: {error}");
}

#[test]
fn notify_unconfirmed_names_real_channels() {
    let config = |routes: &str| {
        format!(
            r#"
            [page]
            [server]
            [alerts]
            notify_unconfirmed = {routes}
            [[channels]]
            name = "ops"
            type = "slack"
            webhook_url = "https://x/1"
            "#
        )
    };
    let loaded = load(&config(r#"["ops"]"#)).expect("valid");
    assert_eq!(
        loaded.alerts.notify_unconfirmed.as_deref(),
        Some(["ops".to_owned()].as_slice())
    );
    let error = load(&config(r#"["typo"]"#)).unwrap_err().to_string();
    assert!(
        error.contains("alerts.notify_unconfirmed: notify references unknown channel"),
        "got: {error}"
    );
}

#[test]
fn parses_health_and_peers() {
    let config = parse(
        r#"
            [page]
            [server]
            [health]
            id = "hora-a"
            quorum = true
            [[peers]]
            id = "hora-b"
            name = "Hora B"
            ping_url = "https://b.example/api/push/hora-a"
            ping_token = "tok"
            listen_token = "a-long-enough-listen-token"
            expect_every_secs = 90
        "#,
    );
    let health = config.health.as_ref().expect("health");
    assert_eq!(health.id, "hora-a");
    assert_eq!(health.interval_secs, 60); // default
    assert!(health.quorum);
    let peer = &config.peers[0];
    assert!(peer.is_watched());
    assert_eq!(peer.listen_id(), "hora-b"); // defaults to id
    assert_eq!(
        peer.effective_witness_url().as_deref(),
        Some("https://b.example/healthz")
    );
    validate(&config).expect("valid health + peers");
}

#[test]
fn rejects_peers_without_health() {
    let error = load(
        r#"
            [page]
            [server]
            [[peers]]
            id = "hora-b"
            name = "Hora B"
            ping_url = "https://b.example/api/push/hora-a"
        "#,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("require a [health] section"), "got: {error}");
}

#[test]
fn rejects_peer_that_does_nothing() {
    let error = load(
        r#"
            [page]
            [server]
            [health]
            id = "hora-a"
            [[peers]]
            id = "hora-b"
            name = "Hora B"
        "#,
    )
    .unwrap_err()
    .to_string();
    assert!(
        error.contains("ping_url") && error.contains("expect_every_secs"),
        "got: {error}"
    );
}

#[test]
fn rejects_peer_listen_id_clashing_with_monitor() {
    let error = load(
        r#"
            [page]
            [server]
            [health]
            id = "hora-a"
            [[monitors]]
            id = "shared"
            name = "Web"
            target = "https://example.com"
            interval_secs = 60
            [[peers]]
            id = "hora-b"
            name = "Hora B"
            listen_id = "shared"
            expect_every_secs = 90
            listen_token = "a-long-enough-listen-token"
        "#,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("clashes with a monitor id"), "got: {error}");
}

#[test]
fn out_only_peer_is_valid_without_watch() {
    let config = parse(
        r#"
            [page]
            [server]
            [health]
            id = "hora-a"
            [[peers]]
            id = "hc"
            name = "healthchecks.io"
            ping_url = "https://hc-ping.com/abc"
        "#,
    );
    assert!(!config.peers[0].is_watched());
    validate(&config).expect("OUT-only peer valid");
}

/// A dead-man receiver is not a node of the mesh: nothing is derived from its
/// URL, neither a witness nor somewhere to send this node's targets.
#[test]
fn an_external_receiver_is_never_asked_anything() {
    let mesh = |peer: &str| {
        parse(&format!(
            "[page]\n[server]\n[health]\nid = \"hora-a\"\n\
             [[peers]]\nid = \"p\"\nname = \"P\"\n{peer}\n"
        ))
    };
    let config = mesh("ping_url = \"https://hc-ping.com/abc\"");
    let peer = &config.peers[0];
    assert_eq!(peer.effective_witness_url(), None);
    assert_eq!(peer.probe_url(), None);
    assert_eq!(peer.monitors_url(), None);
    assert!(!peer.is_hora_node());
    assert_eq!(config.mesh_id(), None);

    // A peer that is only watched may be a cron job.
    let config = mesh("expect_every_secs = 60\nlisten_token = \"a-long-enough-listen-token\"");
    assert_eq!(config.mesh_id(), None);

    // Each of these is only ever said of another Hora.
    for hora in [
        "ping_url = \"https://b.example/api/push/a\"\nping_token = \"tok\"",
        "ping_url = \"https://b.example/api/push/a\"\nwitness_url = \"https://b.example/healthz\"",
        "expect_every_secs = 60\nlisten_token = \"a-long-enough-listen-token\"\n\
         accept_maintenance_secs = 900",
    ] {
        assert_eq!(mesh(hora).mesh_id(), Some("hora-a"), "{hora}");
    }

    // An explicit witness_url stands without a token (/healthz takes none);
    // the authenticated API is still not asked.
    let config = mesh(
        "ping_url = \"https://b.example/api/push/a\"\nwitness_url = \"https://b.example/healthz\"",
    );
    assert!(config.peers[0].effective_witness_url().is_some());
    assert_eq!(config.peers[0].probe_url(), None);
}

#[test]
fn explicit_witness_url_overrides_derivation() {
    let config = parse(
        r#"
            [page]
            [server]
            [health]
            id = "hora-a"
            [[peers]]
            id = "hora-b"
            name = "Hora B"
            ping_url = "https://b.example:9000/api/push/hora-a"
            witness_url = "https://b.internal/healthz"
            expect_every_secs = 90
            listen_token = "a-long-enough-listen-token"
        "#,
    );
    assert_eq!(
        config.peers[0].effective_witness_url().as_deref(),
        Some("https://b.internal/healthz")
    );
}

#[test]
fn peer_debug_redacts_secrets() {
    let config = parse(
        r#"
            [page]
            [server]
            [health]
            id = "hora-a"
            heartbeat_url = "https://hc-ping.com/sup3rsecret"
            [[peers]]
            id = "hora-b"
            name = "Hora B"
            ping_url = "https://b.example/api/push/hora-a?tok=sup3rsecret"
            ping_token = "tok3n"
            expect_every_secs = 90
            listen_token = "a-long-enough-listen-token"
            witness_url = "https://b.example/healthz?key=sup3rsecret"
        "#,
    );
    let dump = format!("{:?}", config.health) + &format!("{:?}", config.peers);
    assert!(!dump.contains("sup3rsecret"), "url secret leaked: {dump}");
    assert!(!dump.contains("tok3n"), "ping token leaked: {dump}");
}

#[test]
fn parses_group_and_depends_on() {
    let config = parse(
        r#"
            [page]
            [server]
            [[monitors]]
            id = "db"
            name = "DB"
            kind = "tcp"
            target = "db:5432"
            interval_secs = 30
            group = "infra"
            [[monitors]]
            id = "api"
            name = "API"
            target = "https://api.example"
            interval_secs = 30
            group = "app"
            depends_on = ["db"]
        "#,
    );
    assert_eq!(config.monitors[0].group.as_deref(), Some("infra"));
    assert_eq!(
        config.monitors[1].depends_on.as_deref(),
        Some(&vec!["db".to_owned()][..])
    );
    validate(&config).expect("valid topology");
}

#[test]
fn rejects_depends_on_unknown_monitor() {
    let error = load(
        r#"
            [page]
            [server]
            [[monitors]]
            id = "api"
            name = "API"
            target = "https://api.example"
            interval_secs = 30
            depends_on = ["ghost"]
        "#,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("unknown monitor"), "got: {error}");
}

#[test]
fn rejects_dependency_cycle() {
    let error = load(
        r#"
            [page]
            [server]
            [[monitors]]
            id = "a"
            name = "A"
            target = "https://a.example"
            interval_secs = 30
            depends_on = ["b"]
            [[monitors]]
            id = "b"
            name = "B"
            target = "https://b.example"
            interval_secs = 30
            depends_on = ["a"]
        "#,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("cycle"), "got: {error}");
}

#[test]
fn parses_icmp_monitor() {
    let config = parse(
        r#"
            [page]
            [server]
            [[monitors]]
            id = "host"
            name = "Host"
            kind = "icmp"
            target = "192.0.2.1"
            interval_secs = 30
        "#,
    );
    assert_eq!(config.monitors[0].kind(), Kind::Icmp);
    // ICMP is not HTTPS, so no certificate check.
    assert!(!config.monitors[0].checks_cert());
    validate(&config).expect("valid icmp monitor");
}

#[test]
fn rejects_icmp_target_with_scheme_or_port() {
    for bad in ["https://example.com", "1.2.3.4:443", "a/b"] {
        let error = load(&format!(
            r#"
                [page]
                [server]
                [[monitors]]
                id = "host"
                name = "Host"
                kind = "icmp"
                target = "{bad}"
                interval_secs = 30
            "#
        ))
        .unwrap_err()
        .to_string();
        assert!(error.contains("bare host or IP"), "{bad} -> {error}");
    }
}

#[test]
fn accepts_dns_monitor() {
    let config = parse(
        r#"
            [page]
            [server]
            [[monitors]]
            id = "dns"
            name = "DNS"
            kind = "dns"
            target = "example.com"
            interval_secs = 300
            dns_record = "A"
            dns_expected = "1.2.3.4, 5.6.7.8"
            dns_resolver = "9.9.9.9:53"
        "#,
    );
    validate(&config).expect("valid dns monitor");
    let monitor = dns_spec(&config.monitors[0]);
    assert_eq!(monitor.resolver, Some("9.9.9.9:53".parse().unwrap()));
    assert_eq!(monitor.record, DnsRecord::A);
}

#[test]
fn dns_fields_parse_once_at_load() {
    // Bracketed IPv6 resolvers (what `hora import kuma` emits) and
    // lowercase record types are accepted and typed.
    let config = parse(
        r#"
            [page]
            [server]
            [[monitors]]
            id = "dns"
            name = "DNS"
            kind = "dns"
            target = "example.com"
            interval_secs = 300
            dns_record = "aaaa"
            dns_resolver = "[2620:fe::fe]:53"
        "#,
    );
    validate(&config).expect("valid dns monitor");
    let monitor = dns_spec(&config.monitors[0]);
    assert_eq!(monitor.resolver, Some("[2620:fe::fe]:53".parse().unwrap()));
    assert_eq!(monitor.record, DnsRecord::Aaaa);
}

#[test]
fn host_port_parsing_is_bracket_aware() {
    assert_eq!(split_host_port("db:5432"), Some(("db", 5432)));
    assert_eq!(
        split_host_port("[2001:db8::1]:443"),
        Some(("2001:db8::1", 443))
    );
    // Unbracketed IPv6 + port is ambiguous; missing or bad parts fail.
    assert_eq!(split_host_port("::1:80"), None);
    assert_eq!(split_host_port(":80"), None);
    assert_eq!(split_host_port("db"), None);
    assert_eq!(split_host_port("db:http"), None);
    assert_eq!(split_host_port("[not-v6]:80"), None);
    assert_eq!(split_host_port("[::1]"), None);

    let tcp = |target: &str| Monitor::ad_hoc(Kind::Tcp, target.to_owned());
    assert!(tcp("[::1]:80").is_ok());
    let error = tcp("::1:80").unwrap_err().to_string();
    assert!(error.contains("must be host:port"), "{error}");
}

#[test]
fn periods_and_status_are_bounded() {
    let check = |field: &str| {
        load(&format!(
            r#"
                [page]
                [server]
                [[monitors]]
                id = "web"
                name = "Web"
                target = "https://example.com"
                {field}
            "#
        ))
        .map_err(|err| err.to_string())
    };
    // A typo'd huge interval fails at load instead of panicking a task.
    let error = check("interval_secs = 86400000000000").unwrap_err();
    assert!(error.contains("at most"), "{error}");
    let error = check("interval_secs = 60\ntimeout_secs = 86400000000000").unwrap_err();
    assert!(error.contains("timeout_secs must be at most"), "{error}");
    assert!(check("interval_secs = 2592000").is_ok());
    // Out-of-range expected statuses could never match a response.
    for status in [0, 99, 600, 1000] {
        let error = check(&format!("interval_secs = 60\nexpected_status = {status}")).unwrap_err();
        assert!(error.contains("not an HTTP status"), "{error}");
    }
    assert!(check("interval_secs = 60\nexpected_status = 301").is_ok());

    let peer = |every: u64| {
        let config = parse(&format!(
            r#"
                [page]
                [server]
                [health]
                id = "a"
                [[peers]]
                id = "b"
                name = "B"
                expect_every_secs = {every}
                listen_token = "a-long-enough-listen-token"
            "#
        ));
        validate(&config).map_err(|err| err.to_string())
    };
    assert!(peer(90).is_ok());
    let error = peer(86_400_000_000).unwrap_err();
    assert!(
        error.contains("expect_every_secs must be at most"),
        "{error}"
    );
}

#[test]
fn exec_dir_is_canonicalized_at_load() {
    let config = parse_with_exec_dir(MINIMAL, Some(std::env::temp_dir())).expect("config");
    assert_eq!(
        config.exec_dir,
        Some(std::env::temp_dir().canonicalize().unwrap())
    );
}

#[test]
fn rejects_invalid_dns_monitor() {
    for (field, message) in [
        ("dns_record = \"WHATEVER\"", "unsupported dns_record"),
        ("dns_resolver = \"no-port\"", "must be host:port"),
        ("dns_resolver = \"host:notaport\"", "must be host:port"),
        // Unbracketed IPv6 is ambiguous; a hostname can't be the resolver.
        ("dns_resolver = \"2620:fe::fe:53\"", "must be host:port"),
        ("dns_resolver = \"dns.google:53\"", "not a hostname"),
    ] {
        let error = load(&format!(
            r#"
                [page]
                [server]
                [[monitors]]
                id = "dns"
                name = "DNS"
                kind = "dns"
                target = "example.com"
                interval_secs = 300
                {field}
            "#
        ))
        .unwrap_err()
        .to_string();
        assert!(error.contains(message), "{field} -> {error}");
    }
}

#[test]
fn rejects_dns_target_with_scheme() {
    let error = load(
        r#"
            [page]
            [server]
            [[monitors]]
            id = "dns"
            name = "DNS"
            kind = "dns"
            target = "https://example.com"
            interval_secs = 300
        "#,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("must be a hostname"), "{error}");
}

#[test]
fn rejects_dns_fields_on_http() {
    let error = load(
        r#"
            [page]
            [server]
            [[monitors]]
            id = "web"
            name = "Web"
            target = "https://example.com"
            interval_secs = 60
            dns_record = "A"
        "#,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("require a dns monitor"), "{error}");
}

#[test]
fn private_monitor_requires_auth_token() {
    let private = r#"
            [page]
            [server]
            {token}
            [[monitors]]
            id = "internal"
            name = "Internal"
            target = "https://internal.example"
            interval_secs = 60
            public = false
        "#;

    let error = load(&private.replace("{token}", ""))
        .unwrap_err()
        .to_string();
    assert!(error.contains("requires server.auth_token"), "{error}");

    let config = parse(&private.replace("{token}", "auth_token = \"0123456789abcdef\""));
    validate(&config).expect("private monitor with token is valid");
    // The read-only token opens a private monitor too.
    let config = parse(&private.replace("{token}", "view_token = \"fedcba9876543210\""));
    validate(&config).expect("private monitor with a view token is valid");

    // An interpolated-but-unset token expands to "" - now rejected outright
    // (an empty token would authorize a blank `?token=`), not silently treated
    // as "no token".
    let error = load(&private.replace("{token}", "auth_token = \"\""))
        .unwrap_err()
        .to_string();
    assert!(error.contains("auth_token must not be empty"), "{error}");
}

#[test]
fn cert_pin_must_be_hex_and_is_lowercased() {
    let cfg = |pin: &str| {
        format!(
            r#"
                [page]
                [server]
                [[monitors]]
                id = "web"
                name = "Web"
                target = "https://example.com"
                interval_secs = 60
                cert_pin = "{pin}"
            "#
        )
    };

    // Wrong length / non-hex is rejected at load.
    let err = super::parse(&cfg("abc")).unwrap_err().to_string();
    assert!(err.contains("cert_pin must be 64 hex"), "{err}");

    // A valid pin typed in upper case is normalized to lowercase, so it
    // matches the lowercase fingerprint Hora computes from the cert.
    let config = super::parse(&cfg(&"A".repeat(64))).expect("valid pin");
    let lower = "a".repeat(64);
    assert_eq!(config.monitors[0].cert_pin.as_deref(), Some(lower.as_str()));
}

#[test]
fn starttls_is_tcp_only_and_protocol_checked() {
    let cfg = |kind_and_target: &str, mode: &str| {
        format!(
            r#"
                [page]
                [server]
                [[monitors]]
                id = "mail"
                name = "Mail"
                {kind_and_target}
                interval_secs = 60
                starttls = "{mode}"
            "#
        )
    };

    // The happy path: a tcp monitor speaking one of the known protocols.
    let config = super::parse(&cfg(
        "kind = \"tcp\"\ntarget = \"mail.example.org:587\"",
        "smtp",
    ))
    .expect("valid starttls monitor");
    assert!(config.monitors[0].checks_cert());
    // check_cert = false still turns the watcher off.
    let off = super::parse(&cfg(
        "kind = \"tcp\"\ntarget = \"mail.example.org:143\"\ncheck_cert = false",
        "imap",
    ))
    .expect("valid");
    assert!(!off.monitors[0].checks_cert());

    // Not tcp, or an unknown protocol: rejected at load.
    let err = super::parse(&cfg("target = \"https://example.com\"", "smtp"))
        .unwrap_err()
        .to_string();
    assert!(err.contains("requires a tcp monitor"), "{err}");
    let err = super::parse(&cfg("kind = \"tcp\"\ntarget = \"x:21\"", "ftp"))
        .unwrap_err()
        .to_string();
    assert!(err.contains("\"smtp\" or \"imap\""), "{err}");
}

#[test]
fn ehlo_name_is_smtp_only_and_rfc_shaped() {
    let cfg = |extra: &str| {
        format!(
            r#"
                [page]
                [server]
                [[monitors]]
                id = "mx"
                name = "MX"
                kind = "tcp"
                target = "mail.example.org:25"
                interval_secs = 60
                {extra}
            "#
        )
    };

    for name in [
        "status.example.org",
        "status.example.org.",
        "[192.0.2.1]",
        "[IPv6:2001:db8::1]",
    ] {
        let config = super::parse(&cfg(&format!(
            "starttls = \"smtp\"\nehlo_name = \"{name}\""
        )))
        .unwrap_or_else(|err| panic!("{name}: {err}"));
        assert_eq!(
            config.monitors[0].spec,
            MonitorKind::Tcp(TcpSpec {
                target: "mail.example.org:25".to_owned(),
                starttls: Some(Starttls::Smtp {
                    ehlo_name: Some(name.to_owned())
                }),
                dual_stack: false,
            })
        );
    }

    // A bare label is exactly what port-25 servers refuse; bad literals too.
    for name in [
        "hora",
        "",
        "a..b",
        "-a.b",
        "[hora]",
        "[2001:db8::1]",
        "[IPv6:1.2.3.4]",
    ] {
        let err = super::parse(&cfg(&format!(
            "starttls = \"smtp\"\nehlo_name = \"{name}\""
        )))
        .unwrap_err()
        .to_string();
        assert!(err.contains("fully qualified"), "{name}: {err}");
    }

    // Meaningless without an SMTP negotiation.
    for extra in [
        "ehlo_name = \"a.example\"",
        "starttls = \"imap\"\nehlo_name = \"a.example\"",
    ] {
        let err = super::parse(&cfg(extra)).unwrap_err().to_string();
        assert!(err.contains("requires starttls"), "{err}");
    }
}

#[test]
fn domain_expiry_must_be_a_bare_domain_and_is_lowercased() {
    let cfg = |domain: &str| {
        format!(
            r#"
                [page]
                [server]
                [[monitors]]
                id = "web"
                name = "Web"
                target = "https://api.example.com"
                interval_secs = 60
                domain_expiry = "{domain}"
            "#
        )
    };

    // URLs, host:port, paths and TLD-only names are rejected at load.
    for bad in [
        "https://example.com",
        "example.com/x",
        "example.com:443",
        "com",
    ] {
        let err = super::parse(&cfg(bad)).unwrap_err().to_string();
        assert!(err.contains("bare domain name"), "{bad}: {err}");
    }

    // Domain names are case-insensitive; canonicalized for RDAP.
    let config = super::parse(&cfg("Example.COM")).expect("valid domain");
    assert_eq!(
        config.monitors[0].domain_expiry.as_deref(),
        Some("example.com")
    );

    // The default warning window parallels the certificate one.
    assert_eq!(config.alerts.domain_expiry_days, 14);
}

/// A monitor with `release`, as the release tests write it.
fn watching(release: &str) -> String {
    format!(
        r#"
            [page]
            [server]
            [[monitors]]
            id = "chat"
            name = "Chat"
            target = "https://chat.example.com"
            interval_secs = 60
            release = {release}
        "#
    )
}

#[test]
fn release_names_its_project_on_one_forge() {
    let cfg = watching;
    // On a Gitea or Forgejo instance, by the repository's address; the
    // instance may be served under a path.
    let upstream = |release: &str| {
        let config = super::parse(&cfg(release)).expect(release);
        let watch = config.monitors[0].release.as_ref().expect("release");
        watch.upstream().expect("an upstream")
    };
    let Upstream::Forge(codeberg) =
        upstream(r#"{ forgejo = "https://codeberg.org/forgejo/forgejo/", current = "v17.0.3" }"#)
    else {
        panic!("a forge");
    };
    assert_eq!(codeberg.project, "forgejo/forgejo");
    assert_eq!(codeberg.page, "https://codeberg.org/forgejo/forgejo");
    assert_eq!(
        codeberg.api,
        "https://codeberg.org/api/v1/repos/forgejo/forgejo"
    );
    let nested = upstream(
        r#"{ gitea = "http://git.lan:3000/forge/infra/tools", current_url = "http://tools.lan/version" }"#,
    );
    assert_eq!(nested.project(), "infra/tools");
    assert_eq!(nested.key(), "http://git.lan:3000/forge/infra/tools");
    let Upstream::Forge(nested) = nested else {
        panic!("a forge");
    };
    assert_eq!(
        nested.api,
        "http://git.lan:3000/forge/api/v1/repos/infra/tools"
    );
    let github = upstream(r#"{ github = "a/b", current = "1" }"#);
    assert_eq!((github.project(), github.key()), ("a/b", "a/b"));

    for (bad, reason) in [
        (r#"{ current = "1" }"#, "exactly one of `github`"),
        (
            r#"{ github = "a/b", forgejo = "https://codeberg.org/a/b", current = "1" }"#,
            "exactly one of `github`",
        ),
        (
            r#"{ gitea = "https://a.example/a/b", forgejo = "https://b.example/a/b", current = "1" }"#,
            "exactly one of `github`",
        ),
        (r#"{ forgejo = "a/b", current = "1" }"#, "release.forgejo"),
        (
            r#"{ gitea = "https://gitea.example.com/repo", current = "1" }"#,
            "release.gitea must be the repository's address",
        ),
        (
            r#"{ gitea = "https://user:pw@gitea.example.com/a/b", current = "1" }"#,
            "release.gitea",
        ),
        (
            r#"{ forgejo = "https://codeberg.org/a/b?tab=releases", current = "1" }"#,
            "release.forgejo",
        ),
        (
            r#"{ forgejo = "ssh://git@codeberg.org/a/b", current = "1" }"#,
            "release.forgejo",
        ),
    ] {
        let err = super::parse(&cfg(bad)).unwrap_err().to_string();
        assert!(err.contains(reason), "{bad}: {err}");
    }
}

#[test]
fn release_names_a_project_and_one_source_for_the_running_version() {
    let cfg = |release: &str| {
        format!(
            r#"
                [page]
                [server]
                [[monitors]]
                id = "chat"
                name = "Chat"
                target = "https://chat.example.com"
                interval_secs = 60
                release = {release}
            "#
        )
    };

    // Written down, or asked of the service (as text, or inside JSON).
    let config = super::parse(&cfg(
        r#"{ github = "matrix-construct/tuwunel", current = "v1.9.1" }"#,
    ))
    .expect("a literal version");
    let release = config.monitors[0].release.as_ref().expect("release");
    assert_eq!(release.github.as_deref(), Some("matrix-construct/tuwunel"));
    assert_eq!(release.current.as_deref(), Some("v1.9.1"));
    super::parse(&cfg(
            r#"{ github = "element-hq/element-web", current_url = "https://chat.example.com/version" }"#,
        ))
        .expect("a version read as text");
    super::parse(&cfg(
            r#"{ github = "a/b", current_url = "https://x.example/v", current_query = "$.server.version" }"#,
        ))
        .expect("a version read inside JSON");

    for (bad, reason) in [
        (r#"{ github = "tuwunel", current = "1" }"#, "owner/repo"),
        (
            r#"{ github = "https://github.com/a/b", current = "1" }"#,
            "owner/repo",
        ),
        (r#"{ github = "a/b" }"#, "exactly one of `current`"),
        (
            r#"{ github = "a/b", current = "1", current_url = "https://x.example" }"#,
            "exactly one of",
        ),
        (r#"{ github = "a/b", current = " " }"#, "is empty"),
        (
            r#"{ github = "a/b", current_url = "x.example/version" }"#,
            "http(s) URL",
        ),
        (
            r#"{ github = "a/b", current = "1", current_query = "$.v" }"#,
            "needs release.current_url",
        ),
        (
            r#"{ github = "a/b", current_url = "https://x.example", current_query = "$[" }"#,
            "invalid release.current_query",
        ),
    ] {
        let err = super::parse(&cfg(bad)).unwrap_err().to_string();
        assert!(err.contains(reason), "{bad}: {err}");
    }
}

#[test]
fn public_error_detail_parses_and_defaults_off() {
    let config = parse(
        r#"
            [page]
            [server]
            [[monitors]]
            id = "a"
            name = "A"
            target = "https://example.com"
            interval_secs = 60
            [[monitors]]
            id = "b"
            name = "B"
            target = "https://example.org"
            interval_secs = 60
            public_error_detail = true
        "#,
    );
    assert!(!config.monitors[0].public_error_detail);
    assert!(config.monitors[1].public_error_detail);
}

#[test]
fn empty_access_token_is_rejected() {
    let toml = r#"
            [page]
            [server]
            [[monitors]]
            id = "beat"
            name = "Beat"
            kind = "push"
            interval_secs = 60
            push_token = ""
        "#;
    let config = parse(toml);
    let err = validate(&config).unwrap_err().to_string();
    assert!(err.contains("push_token must not be empty"), "{err}");
}

#[test]
fn accepts_scheduled_push_monitor() {
    let config = parse(
        r#"
            [page]
            [server]
            [[monitors]]
            id = "backup"
            name = "Backup"
            kind = "push"
            allow_unauthenticated = true
            interval_secs = 60
            schedule = "0 3 * * *"
            grace_secs = 1800
        "#,
    );
    validate(&config).expect("valid scheduled push monitor");
    let MonitorKind::Push(push) = &config.monitors[0].spec else {
        panic!("not a push monitor");
    };
    let schedule = push.schedule.as_ref().expect("a schedule");
    assert_eq!(schedule.grace_secs, 1800);
    // UTC unless the monitor names a zone.
    assert_eq!(schedule.timezone, jiff::tz::TimeZone::UTC);
}

/// A push `schedule` is read in its `timezone`: the job's own clock.
#[test]
fn a_schedule_names_its_time_zone() {
    let config = load(
        r#"
            [page]
            [server]
            [[monitors]]
            id = "backup"
            name = "Backup"
            kind = "push"
            allow_unauthenticated = true
            interval_secs = 60
            schedule = "0 3 * * *"
            timezone = "Europe/Berlin"
        "#,
    )
    .expect("valid scheduled push monitor");
    let MonitorKind::Push(push) = &config.monitors[0].spec else {
        panic!("not a push monitor");
    };
    let schedule = push.schedule.as_ref().expect("a schedule");
    assert_eq!(schedule.timezone.iana_name(), Some("Europe/Berlin"));
}

#[test]
fn rejects_bad_schedule_combinations() {
    for (fields, message) in [
        ("schedule = \"0 3 * * *\"", "requires a push monitor"),
        (
            "kind = \"push\"\nschedule = \"99 99 * * *\"",
            "invalid schedule",
        ),
        (
            "kind = \"push\"\ngrace_secs = 600",
            "grace_secs requires a schedule",
        ),
        (
            "kind = \"push\"\ntimezone = \"Europe/Berlin\"",
            "timezone requires a schedule",
        ),
        (
            "kind = \"push\"\nschedule = \"0 3 * * *\"\ntimezone = \"Europe/Atlantis\"",
            "unknown timezone",
        ),
    ] {
        let error = load(&format!(
            r#"
                [page]
                [server]
                [[monitors]]
                id = "m"
                name = "M"
                target = "https://example.com"
                interval_secs = 60
                {fields}
            "#
        ))
        .unwrap_err()
        .to_string();
        assert!(error.contains(message), "{fields} -> {error}");
    }
}

#[test]
fn slo_uptime_parses_to_basis_points() {
    let config = parse(
        r#"
            [page]
            [server]
            [[monitors]]
            id = "api"
            name = "API"
            target = "https://example.com"
            interval_secs = 60
            slo_uptime = 99.9
            slo_window_days = 7
        "#,
    );
    validate(&config).expect("valid slo");
    assert_eq!(config.monitors[0].slo_uptime, Some(9990));
    assert_eq!(config.monitors[0].slo_window_days(), 7);

    // Out-of-range targets are rejected at parse time.
    let bad = toml::from_str::<Config>(
        r#"
            [page]
            [server]
            [[monitors]]
            id = "api"
            name = "API"
            target = "https://example.com"
            interval_secs = 60
            slo_uptime = 150.0
        "#,
    );
    assert!(bad.is_err());
}

#[test]
fn probe_retries_default_and_bounds() {
    let config = parse(MINIMAL);
    assert_eq!(config.monitors[0].probe_retries(), 1);

    let config = parse(
        r#"
            [page]
            [server]
            [[monitors]]
            id = "raw"
            name = "Raw"
            target = "https://example.com"
            interval_secs = 60
            probe_retries = 0
        "#,
    );
    validate(&config).expect("0 disables retries");
    assert_eq!(config.monitors[0].probe_retries(), 0);

    let error = load(
        r#"
            [page]
            [server]
            [[monitors]]
            id = "m"
            name = "M"
            target = "https://example.com"
            interval_secs = 60
            probe_retries = 6
        "#,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("at most 5"), "{error}");
}

#[test]
fn rejects_slo_window_without_target() {
    let error = load(
        r#"
            [page]
            [server]
            [[monitors]]
            id = "api"
            name = "API"
            target = "https://example.com"
            interval_secs = 60
            slo_window_days = 30
        "#,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("requires slo_uptime"), "{error}");
}

/// The shipped example, as `hora check` reads it.
const EXAMPLE: &str = include_str!("../../../../config.example.toml");

/// Uncomment the lines of `text` from the one starting with `from` to the
/// next blank line (`# key = value  # note` becomes `key = value  # note`).
fn uncomment_block(text: &str, from: &str) -> String {
    let start = text
        .find(from)
        .unwrap_or_else(|| panic!("{from:?} not in the example"));
    let end = text[start..]
        .find("\n\n")
        .map_or(text.len(), |at| start + at);
    let block: String = text[start..end]
        .lines()
        .map(|line| line.strip_prefix("# ").unwrap_or(line))
        .collect::<Vec<_>>()
        .join("\n");
    format!("{}{block}{}", &text[..start], &text[end..])
}

/// Every `[[monitors]]` table of a config, as plain TOML values.
fn raw_monitors(text: &str) -> Vec<toml::Table> {
    let table: toml::Table = toml::from_str(text).expect("example parses as TOML");
    table["monitors"]
        .as_array()
        .expect("monitors array")
        .iter()
        .map(|monitor| monitor.as_table().expect("monitor table").clone())
        .collect()
}

#[test]
fn the_example_config_round_trips_into_typed_monitors() {
    let config = super::parse_with_exec_dir(EXAMPLE, None).expect("the example loads");
    let raw = raw_monitors(EXAMPLE);
    assert_eq!(config.monitors.len(), raw.len());
    for (monitor, table) in config.monitors.iter().zip(&raw) {
        // Kind and target survive as written: the target is the identity
        // peers compare, so it must not be normalized.
        let kind = table
            .get("kind")
            .and_then(toml::Value::as_str)
            .unwrap_or("http");
        assert_eq!(monitor.kind().as_str(), kind, "{}", monitor.id);
        let target = table
            .get("target")
            .and_then(toml::Value::as_str)
            .unwrap_or("");
        assert_eq!(monitor.target(), target, "{}", monitor.id);
        assert_eq!(
            Some(monitor.interval_secs),
            table["interval_secs"]
                .as_integer()
                .and_then(|n| u64::try_from(n).ok())
        );
    }
    let smtp = config.find_monitor("smtp").expect("smtp monitor");
    assert_eq!(
        crate::cert::starttls_of(smtp),
        Some(&Starttls::Smtp { ehlo_name: None })
    );
    assert!(smtp.checks_cert());
    let backup = config.find_monitor("nightly-backup").expect("push monitor");
    assert_eq!(
        backup.spec,
        MonitorKind::Push(PushSpec {
            schedule: None,
            kuma_push: false
        })
    );
}

#[test]
fn the_example_config_optional_settings_land_in_their_kind() {
    // The commented-out settings of the example, switched on: each lands in
    // its kind's typed settings, parsed.
    let mut text = EXAMPLE.to_owned();
    for from in [
        "# keyword = \"operational\"",
        "# ehlo_name = ",
        "# push_token = ",
        "# [[monitors]]\n# id = \"raid\"",
        "# [[monitors]]\n# id = \"dns-check\"",
    ] {
        text = uncomment_block(&text, from);
    }
    // `${BACKUP_TOKEN}` is unset here: give the token a value of its own,
    // and drop the opt-out the example ships with in its place.
    let text = text
        .replace("${BACKUP_TOKEN}", "a-long-enough-backup-token")
        .replace("allow_unauthenticated = true", "");
    let exec_dir = std::env::temp_dir();
    let config = super::parse_with_exec_dir(&text, Some(exec_dir)).expect("the example loads");
    assert_eq!(config.monitors.len(), raw_monitors(&text).len());

    let api = http_spec(config.find_monitor("api").expect("api"));
    let keyword = api.keyword.as_ref().expect("keyword");
    assert_eq!(
        (keyword.text.as_str(), keyword.invert),
        ("operational", false)
    );
    let json = api.json.as_ref().expect("json assertion");
    assert_eq!(
        (json.query.raw(), json.expected.as_deref()),
        ("$.status", Some("ok"))
    );
    let number = api.number.as_ref().expect("number assertion");
    assert_eq!(
        (number.regex.raw(), number.min, number.max),
        (r#"ships">(\d+)<"#, Some(1), Some(500))
    );
    assert_eq!(api.max_body_kb, Some(256));

    let smtp = config.find_monitor("smtp").expect("smtp");
    assert_eq!(
        crate::cert::starttls_of(smtp),
        Some(&Starttls::Smtp {
            ehlo_name: Some("status.example.com".to_owned())
        })
    );

    let backup = config.find_monitor("nightly-backup").expect("push");
    assert_eq!(
        backup.push_token.as_ref().map(AsRef::as_ref),
        Some("a-long-enough-backup-token")
    );
    let MonitorKind::Push(push) = &backup.spec else {
        panic!("not a push monitor");
    };
    let schedule = push.schedule.as_ref().expect("schedule");
    assert_eq!(
        (schedule.cron.raw(), schedule.grace_secs),
        ("0 3 * * *", 1800)
    );

    let raid = config.find_monitor("raid").expect("exec");
    assert_eq!(
        raid.spec,
        MonitorKind::Exec(ExecSpec {
            program: "check_raid".to_owned(),
            args: vec!["--no-sudo".to_owned()],
        })
    );
    assert_eq!(raid.target(), "");

    let dns = dns_spec(config.find_monitor("dns-check").expect("dns"));
    assert_eq!(dns.record, DnsRecord::A);
    assert_eq!(dns.expected.as_deref(), Some("1.2.3.4"));
    assert_eq!(dns.resolver, Some("8.8.8.8:53".parse().unwrap()));
}

#[test]
fn settings_of_another_kind_that_always_loaded_still_load() {
    // Never refused before the typed monitor, so still accepted - and
    // dropped (with a warning), since this kind has no use for them.
    let config = load(
        r#"
            [page]
            [server]
            [[monitors]]
            id = "db"
            name = "DB"
            kind = "tcp"
            target = "db.example.com:5432"
            interval_secs = 60
            expected_status = 200
            headers = { Accept = "text/html" }
            max_body_kb = 64
        "#,
    )
    .expect("loads as before");
    assert_eq!(
        config.monitors[0].spec,
        MonitorKind::Tcp(TcpSpec {
            target: "db.example.com:5432".to_owned(),
            starttls: None,
            dual_stack: false,
        })
    );
}

#[test]
fn a_monitor_error_reads_as_before() {
    // Validation now runs as the table is read; the message the operator
    // sees is still the monitor's own, without the decoder's decoration.
    let error = load(
        r#"
            [page]
            [server]
            [[monitors]]
            id = "db"
            name = "DB"
            kind = "tcp"
            target = "db.example.com:5432"
            interval_secs = 60
            keyword = "ok"
        "#,
    )
    .unwrap_err()
    .to_string();
    assert_eq!(
        error,
        "monitor db: keyword/json_query/number_regex/proxy require an http monitor"
    );
}

/// `[page] logo` (and `logo_dark`) is read relative to the config file, typed
/// by extension and versioned by its bytes; a missing, oversized or unknown
/// file fails the load, and so does a dark logo without a light one.
#[test]
fn page_logo_is_read_next_to_the_config() {
    let dir = std::env::temp_dir().join(format!("hora-logo-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let config_path = dir.join("config.toml");
    let write_config = |logo: &str| {
        std::fs::write(
            &config_path,
            MINIMAL.replace("[page]", &format!("[page]\nlogo = \"{logo}\"")),
        )
        .unwrap();
    };

    std::fs::write(dir.join("mark.svg"), "<svg/>").unwrap();
    write_config("mark.svg");
    let config = super::load_from(&config_path).expect("loads");
    let logo = config.page.logo_image.expect("logo read");
    assert_eq!(logo.content_type, "image/svg+xml");
    assert_eq!(&*logo.bytes, b"<svg/>");
    assert_eq!(logo.version.len(), 12);

    std::fs::write(dir.join("mark.svg"), "<svg></svg>").unwrap();
    let again = super::load_from(&config_path).expect("loads");
    assert_ne!(again.page.logo_image.expect("logo").version, logo.version);

    // The hot reload's entry point (the text it already read, plus the path)
    // resolves the logo too: a config edit must not drop it until restart.
    let raw = std::fs::read_to_string(&config_path).unwrap();
    let reloaded = super::parse_at(&raw, &config_path).expect("reloads");
    assert!(reloaded.page.logo_image.is_some());

    std::fs::write(dir.join("mark-dark.svg"), "<svg/>").unwrap();
    std::fs::write(
        &config_path,
        MINIMAL.replace(
            "[page]",
            "[page]\nlogo = \"mark.svg\"\nlogo_dark = \"mark-dark.svg\"",
        ),
    )
    .unwrap();
    let both = super::load_from(&config_path).expect("loads");
    assert_eq!(
        &*both.page.logo_dark_image.expect("dark logo").bytes,
        b"<svg/>"
    );

    std::fs::write(
        &config_path,
        MINIMAL.replace("[page]", "[page]\nlogo_dark = \"mark-dark.svg\""),
    )
    .unwrap();
    let err = format!("{:#}", super::load_from(&config_path).unwrap_err());
    assert!(err.contains("logo_dark needs page.logo"), "{err}");

    write_config("missing.png");
    let err = format!("{:#}", super::load_from(&config_path).unwrap_err());
    assert!(err.contains("missing.png"), "{err}");

    std::fs::write(dir.join("mark.gif"), "GIF89a").unwrap();
    write_config("mark.gif");
    let err = format!("{:#}", super::load_from(&config_path).unwrap_err());
    assert!(err.contains(".svg, .png, .webp or .jpg"), "{err}");

    std::fs::write(dir.join("huge.png"), vec![0_u8; 256 * 1024 + 1]).unwrap();
    write_config("huge.png");
    let err = format!("{:#}", super::load_from(&config_path).unwrap_err());
    assert!(err.contains("the limit is"), "{err}");

    std::fs::remove_dir_all(&dir).unwrap();
}

/// A minimal config around `server` keys and extra tables, for the token rules.
fn with_tokens(server: &str, rest: &str) -> String {
    format!(
        r#"
            [page]
            [server]
            {server}
            [[monitors]]
            id = "web"
            name = "Web"
            target = "https://example.com"
            interval_secs = 60
            group = "A"
            {rest}
        "#
    )
}

#[test]
fn short_access_tokens_are_rejected() {
    let push = |token: &str| {
        format!(
            "[[monitors]]\nid = \"beat\"\nname = \"Beat\"\nkind = \"push\"\n\
             interval_secs = 60\npush_token = \"{token}\""
        )
    };
    let peer = |token: &str| {
        format!(
            "[health]\nid = \"a\"\n[[peers]]\nid = \"b\"\nname = \"B\"\n\
             expect_every_secs = 60\nlisten_token = \"{token}\""
        )
    };
    let short = "fifteen-chars-1";
    let long = "sixteen-chars-12";
    for (label, config) in [
        (
            "server.auth_token",
            with_tokens(&format!("auth_token = \"{short}\""), ""),
        ),
        (
            "server.view_token",
            with_tokens(&format!("view_token = \"{short}\""), ""),
        ),
        (
            "server.group_tokens[\"A\"]",
            with_tokens(&format!("[server.group_tokens]\nA = \"{short}\""), ""),
        ),
        ("monitor beat: push_token", with_tokens("", &push(short))),
        ("peer b: listen_token", with_tokens("", &peer(short))),
    ] {
        let error = load(&config).unwrap_err().to_string();
        assert!(
            error.contains(&format!("{label} is too short: use at least 16 characters")),
            "{label}: {error}"
        );
        // One more character and the same config loads.
        load(&config.replace(short, long)).unwrap_or_else(|err| panic!("{label}: {err}"));
    }
    // An outbound ping_token is the receiver's secret: short only warns.
    load(&with_tokens(
        "",
        "[health]\nid = \"a\"\n[[peers]]\nid = \"b\"\nname = \"B\"\n\
         ping_url = \"https://hc-ping.com/x\"\nping_token = \"short\"",
    ))
    .expect("a short ping_token loads");
}

#[test]
fn view_token_is_validated_like_the_operator_token() {
    let error = load(&with_tokens("view_token = \"\"", ""))
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("server.view_token must not be empty"),
        "{error}"
    );
    // The same secret twice would make the read-only token the operator's.
    let error = load(&with_tokens(
        "auth_token = \"0123456789abcdef\"\nview_token = \"0123456789abcdef\"",
        "",
    ))
    .unwrap_err()
    .to_string();
    assert!(
        error.contains("server.view_token must differ from server.auth_token"),
        "{error}"
    );
    let config = parse(&with_tokens(
        "auth_token = \"0123456789abcdef\"\nview_token = \"fedcba9876543210\"",
        "",
    ));
    assert_eq!(
        config.server.view_token.as_ref().map(AsRef::as_ref),
        Some("fedcba9876543210")
    );
    // Redacted like every other secret.
    assert!(!format!("{:?}", config.server).contains("fedcba9876543210"));
}

#[test]
fn push_monitors_require_a_token_or_the_explicit_opt_out() {
    let push = |extra: &str| {
        with_tokens(
            "",
            &format!(
                "[[monitors]]\nid = \"beat\"\nname = \"Beat\"\nkind = \"push\"\n\
                 interval_secs = 60\n{extra}"
            ),
        )
    };
    let error = load(&push("")).unwrap_err().to_string();
    assert!(
        error.contains("monitor beat: a push monitor requires a push_token"),
        "{error}"
    );
    assert!(error.contains("allow_unauthenticated = true"), "{error}");

    let open = parse(&push("allow_unauthenticated = true"));
    assert!(open.monitors[1].allow_unauthenticated);
    assert!(!open.monitors[0].allow_unauthenticated);
    load(&push("push_token = \"a-long-enough-push-token\"")).expect("a token is enough");

    // The opt-out next to a token says two things at once.
    let error = load(&push(
        "allow_unauthenticated = true\npush_token = \"a-long-enough-push-token\"",
    ))
    .unwrap_err()
    .to_string();
    assert!(
        error.contains("allow_unauthenticated contradicts push_token"),
        "{error}"
    );
    // And it means nothing on a monitor Hora probes itself.
    let error = load(&with_tokens(
        "",
        "[[monitors]]\nid = \"api\"\nname = \"API\"\ntarget = \"https://example.org\"\n\
         interval_secs = 60\nallow_unauthenticated = true",
    ))
    .unwrap_err()
    .to_string();
    assert!(
        error.contains("allow_unauthenticated only applies to push monitors"),
        "{error}"
    );
    // A non-push monitor needs no token: push_token there is the alert
    // endpoint's optional credential.
    load(&with_tokens("", "")).expect("an http monitor needs no push_token");
}

#[test]
fn watched_peers_require_a_listen_token_or_the_explicit_opt_out() {
    let peer = |extra: &str| {
        with_tokens(
            "",
            &format!("[health]\nid = \"a\"\n[[peers]]\nid = \"b\"\nname = \"B\"\n{extra}"),
        )
    };
    let error = load(&peer("expect_every_secs = 60"))
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("peer b: a watched peer requires a listen_token"),
        "{error}"
    );
    assert!(error.contains("allow_unauthenticated = true"), "{error}");

    let open = parse(&peer(
        "expect_every_secs = 60\nallow_unauthenticated = true",
    ));
    assert!(open.peers[0].allow_unauthenticated);
    load(&peer(
        "expect_every_secs = 60\nlisten_token = \"a-long-enough-listen-token\"",
    ))
    .expect("a token is enough");
    // An OUT-only peer receives nothing: no token to require.
    load(&peer("ping_url = \"https://hc-ping.com/x\"")).expect("out-only peer");

    let error = load(&peer(
        "expect_every_secs = 60\nallow_unauthenticated = true\n\
         listen_token = \"a-long-enough-listen-token\"",
    ))
    .unwrap_err()
    .to_string();
    assert!(
        error.contains("allow_unauthenticated contradicts listen_token"),
        "{error}"
    );
    let error = load(&peer(
        "ping_url = \"https://hc-ping.com/x\"\nallow_unauthenticated = true",
    ))
    .unwrap_err()
    .to_string();
    assert!(
        error.contains("allow_unauthenticated only applies to a watched peer"),
        "{error}"
    );
}

#[test]
fn a_confirming_peer_must_be_reached_over_https() {
    let mesh = |confirm: bool, ping_url: &str| {
        with_tokens(
            "",
            &format!(
                "[health]\nid = \"a\"\nconfirm_with_peers = {confirm}\n\
                 [[peers]]\nid = \"b\"\nname = \"B\"\nping_url = \"{ping_url}\""
            ),
        )
    };
    let error = load(&mesh(true, "http://b.example/api/push/a"))
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("peer b: confirm_with_peers requires an https ping_url"),
        "{error}"
    );
    // One monitor opting in is enough to ask the peers.
    let error = load(
        &mesh(false, "http://b.example/api/push/a")
            .replace("group = \"A\"", "group = \"A\"\nconfirm_with_peers = true"),
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("requires an https ping_url"), "{error}");

    load(&mesh(true, "https://b.example/api/push/a")).expect("https confirms");
    // The same host has no network path to tamper with.
    for local in [
        "http://127.0.0.1:8080/api/push/a",
        "http://localhost:8080/api/push/a",
        "http://[::1]:8080/api/push/a",
    ] {
        load(&mesh(true, local)).unwrap_or_else(|err| panic!("{local}: {err}"));
    }
    // A name that merely starts like one is not loopback.
    assert!(load(&mesh(true, "http://localhost.example/api/push/a")).is_err());
    // Without confirmation a cleartext heartbeat still only warns.
    load(&mesh(false, "http://b.example/api/push/a")).expect("heartbeat only");
}

#[test]
fn notify_unconfirmed_tells_unset_from_empty() {
    let alerts =
        |line: &str| with_tokens("", "").replace("[page]", &format!("[page]\n[alerts]\n{line}"));
    assert_eq!(parse(&alerts("")).alerts.notify_unconfirmed, None);
    assert_eq!(
        parse(&alerts("notify_unconfirmed = []"))
            .alerts
            .notify_unconfirmed,
        Some(Vec::new())
    );
}

/// `health.heartbeat_url` is checked at load, and its value never quoted.
#[test]
fn the_heartbeat_url_must_be_an_http_url() {
    let with = |url: &str| {
        MINIMAL.to_owned() + &format!("\n[health]\nid = \"node\"\nheartbeat_url = \"{url}\"\n")
    };
    assert!(load(&with("https://hc.example.com/ping/secret-uuid")).is_ok());
    for bad in [
        "hc.example.com/ping/secret-uuid",
        "ftp://hc.example.com/x",
        "https://",
    ] {
        let err = format!("{:#}", load(&with(bad)).expect_err(bad));
        assert!(err.contains("health.heartbeat_url"), "{err}");
        assert!(!err.contains("secret-uuid"), "{err}");
    }
}

/// MINIMAL (one http monitor, "web") with more settings on that monitor.
fn web_with(settings: &str) -> String {
    format!("{MINIMAL}\n{settings}\n")
}

#[test]
fn a_monitor_may_have_its_own_fail_threshold() {
    let two = web_with("fail_threshold = 1")
        + "[[monitors]]\nid = \"api\"\nname = \"API\"\ntarget = \"https://api.example.com\"\n\
           interval_secs = 60\n";
    let config = load(&two).expect("loads");
    assert_eq!(config.fail_threshold("web"), 1, "its own");
    assert_eq!(config.fail_threshold("api"), 3, "the global default");
    // An id that is no monitor (a watched peer) goes by the global one.
    assert_eq!(config.fail_threshold("some-peer"), 3);

    // The global one still decides for every monitor that says nothing, and
    // an override wins in both directions.
    let config = load(&format!("[alerts]\nfail_threshold = 5\n{two}")).expect("loads");
    assert_eq!(config.fail_threshold("web"), 1);
    assert_eq!(config.fail_threshold("api"), 5);
    let config = load(&format!(
        "[alerts]\nfail_threshold = 2\n{}",
        web_with("fail_threshold = 10")
    ))
    .expect("loads");
    assert_eq!(config.fail_threshold("web"), 10);
    // A global 0 was always read as 1; it is not what a monitor inherits.
    let config = load(&format!("[alerts]\nfail_threshold = 0\n{MINIMAL}")).expect("loads");
    assert_eq!(config.fail_threshold("web"), 1);

    let error = format!(
        "{:#}",
        load(&web_with("fail_threshold = 0")).expect_err("0 confirms nothing")
    );
    assert!(
        error.contains("monitor web: fail_threshold must be at least 1"),
        "{error}"
    );
    assert!(load(&web_with("fail_threshold = -1")).is_err());
}

#[test]
fn expected_status_takes_a_status_a_class_or_a_list() {
    let accepted = |settings: &str| {
        let config = load(&web_with(settings)).unwrap_or_else(|err| panic!("{settings}: {err:#}"));
        http_spec(&config.monitors[0])
            .expected_status
            .as_ref()
            .map(ToString::to_string)
    };
    assert_eq!(accepted(""), None);
    // The scalar every existing file uses, unchanged.
    assert_eq!(accepted("expected_status = 200").as_deref(), Some("200"));
    assert_eq!(
        accepted("expected_status = [200, 401]").as_deref(),
        Some("200,401")
    );
    assert_eq!(
        accepted("expected_status = \"2xx\"").as_deref(),
        Some("2xx")
    );
    // One canonical form: sorted, no repeat, no status its class covers.
    assert_eq!(
        accepted("expected_status = [503, \"2XX\", 401, 204, 401]").as_deref(),
        Some("2xx,401,503")
    );

    let config = load(&web_with("expected_status = [\"2xx\", 401]")).unwrap();
    let statuses = http_spec(&config.monitors[0])
        .expected_status
        .as_ref()
        .unwrap();
    for (status, up) in [
        (200, true),
        (299, true),
        (401, true),
        (301, false),
        (403, false),
    ] {
        assert_eq!(statuses.matches(status), up, "{status}");
    }
    assert!(!statuses.accepts_redirect());
    let redirect = |list: &str| ExpectedStatus::parse_list(list).unwrap().accepts_redirect();
    assert!(redirect("200,301") && redirect("3xx") && !redirect("200,404"));

    for (settings, why) in [
        ("expected_status = []", "lists no status"),
        ("expected_status = [200, 600]", "600 is not an HTTP status"),
        ("expected_status = -1", "-1 is not an HTTP status"),
        ("expected_status = 70000", "70000 is not an HTTP status"),
        ("expected_status = \"200\"", "not a status class"),
        ("expected_status = [\"20x\"]", "not a status class"),
        ("expected_status = \"6xx\"", "not a status class"),
    ] {
        let error = format!("{:#}", load(&web_with(settings)).expect_err(settings));
        assert!(error.contains("monitor web: "), "{settings}: {error}");
        assert!(error.contains(why), "{settings}: {error}");
    }
}

#[test]
fn method_is_get_or_head_and_head_asserts_no_body() {
    let method = |settings: &str| {
        let config = load(&web_with(settings)).unwrap_or_else(|err| panic!("{settings}: {err:#}"));
        http_spec(&config.monitors[0]).method
    };
    assert_eq!(method(""), HttpMethod::Get);
    assert_eq!(method("method = \"GET\""), HttpMethod::Get);
    assert_eq!(method("method = \"HEAD\""), HttpMethod::Head);
    assert_eq!(method("method = \"head\""), HttpMethod::Head);
    // What a HEAD can still be judged on: the status.
    assert_eq!(
        method("method = \"HEAD\"\nexpected_status = [200, 405]"),
        HttpMethod::Head
    );

    let refused = |settings: &str| format!("{:#}", load(&web_with(settings)).expect_err(settings));
    for other in ["POST", "PUT", "DELETE", "bad method", ""] {
        let error = refused(&format!("method = {other:?}"));
        assert!(error.contains("monitor web: method"), "{error}");
        assert!(error.contains("\"GET\" or \"HEAD\""), "{error}");
    }
    for assertion in [
        "keyword = \"ok\"",
        "json_query = \"$.status\"",
        "number_regex = \"(\\\\d+)\"",
    ] {
        let error = refused(&format!("method = \"HEAD\"\n{assertion}"));
        assert!(
            error.contains("monitor web: method = \"HEAD\" gets no response body"),
            "{error}"
        );
        // The same assertion on a GET is what it always was.
        assert!(load(&web_with(&format!("method = \"GET\"\n{assertion}"))).is_ok());
    }
    let tcp = "[page]\n[server]\n[[monitors]]\nid = \"db\"\nname = \"DB\"\nkind = \"tcp\"\n\
               target = \"db.example.com:5432\"\ninterval_secs = 60\nmethod = \"HEAD\"\n";
    let error = format!("{:#}", load(tcp).expect_err("tcp"));
    assert!(
        error.contains("monitor db: method requires an http monitor"),
        "{error}"
    );
}

/// The summary's idle pause: unset by default, bounded when set.
#[test]
fn summary_idle_refresh_is_bounded() {
    assert_eq!(
        load(MINIMAL).unwrap().server.summary_idle_refresh_secs,
        None
    );
    let at = |secs: &str| {
        load(&MINIMAL.replace(
            "[server]",
            &format!("[server]\nsummary_idle_refresh_secs = {secs}"),
        ))
    };
    assert_eq!(
        at("300").unwrap().server.summary_idle_refresh_secs,
        Some(300)
    );
    for bad in ["0", "4", "3601"] {
        assert!(at(bad).is_err(), "{bad}");
    }
}

/// The display zone: UTC by default, an IANA name when set, refused when
/// the built-in database does not know it.
#[test]
fn the_display_zone_is_an_iana_name() {
    let server = load(MINIMAL).unwrap().server;
    assert_eq!(server.timezone, None);
    assert_eq!(server.zone(), jiff::tz::TimeZone::UTC);
    let at = |zone: &str| {
        load(&MINIMAL.replace("[server]", &format!("[server]\ntimezone = \"{zone}\"")))
    };
    let berlin = at("Europe/Berlin").unwrap().server.zone();
    assert_eq!(berlin.iana_name(), Some("Europe/Berlin"));
    let noon = hora_core_noon();
    assert_eq!(berlin.to_datetime(noon).to_string(), "2026-12-28T13:00:00");
    // The host's zone, whatever it is here; and before the load, from the
    // text alone.
    assert!(at("system").is_ok());
    assert_eq!(
        super::peek_zone("[server]\ntimezone = \"Europe/Berlin\"\n").iana_name(),
        Some("Europe/Berlin")
    );
    for unsaid in [
        "",
        "[server]\n",
        "[server]\ntimezone = \"${TZ}\"\n",
        "[server",
    ] {
        assert_eq!(
            super::peek_zone(unsaid),
            jiff::tz::TimeZone::UTC,
            "{unsaid}"
        );
    }
    for bad in ["Europe/Atlantis", "", "+01:00", "local"] {
        let error = at(bad).expect_err(bad).to_string();
        assert!(error.contains("server.timezone"), "{error}");
    }
}

fn hora_core_noon() -> jiff::Timestamp {
    "2026-12-28T12:00:00Z".parse().expect("a date")
}

/// The database sizing: unset by default, read inline, bounded when set.
#[test]
fn database_sizing_is_bounded() {
    assert!(load(MINIMAL).unwrap().server.database.is_none());
    let sized = MINIMAL.replace(
        "[server]",
        "[server]\ndatabase = { cache_kib = 2048, max_connections = 4 }",
    );
    let database = load(&sized).unwrap().server.database.expect("database");
    assert_eq!(
        (database.cache_kib, database.max_connections),
        (Some(2048), Some(4))
    );
    for bad in [
        "cache_kib = 0",
        "cache_kib = 63",
        "cache_kib = 1048577",
        "max_connections = 0",
        "max_connections = 65",
        "pool = 3",
    ] {
        let toml = MINIMAL.replace("[server]", &format!("[server]\ndatabase = {{ {bad} }}"));
        assert!(load(&toml).is_err(), "{bad}");
    }
}

/// A Kuma push URL is opt-in, and its token - the path segment that finds
/// the monitor - must exist, be URL-safe, unique, and never read as an id.
#[test]
fn kuma_push_requires_unique_url_safe_tokens_that_are_no_id() {
    let job = |id: &str, token: &str| {
        format!(
            "[[monitors]]\nid='{id}'\nname='Job'\nkind='push'\ninterval_secs=60\n\
             kuma_push=true\npush_token='{token}'\n"
        )
    };
    let base = "[page]\n[server]\n";
    let config = load(&format!("{base}{}", job("job", "synthetic-credential"))).unwrap();
    assert!(
        matches!(&config.monitors[0].spec, MonitorKind::Push(push) if push.kuma_push),
        "{:?}",
        config.monitors[0].spec
    );
    // No token, a token with a slash, two monitors on one token, a token
    // that is a monitor id.
    for bad in [
        format!(
            "{base}[[monitors]]\nid='job'\nname='Job'\nkind='push'\ninterval_secs=60\n\
             kuma_push=true\nallow_unauthenticated=true\n"
        ),
        format!("{base}{}", job("job", "synthetic/credential")),
        format!(
            "{base}{}{}",
            job("job", "synthetic-credential"),
            job("job2", "synthetic-credential")
        ),
        format!(
            "{base}{}{}",
            job("job", "synthetic-credential"),
            job("synthetic-credential", "another-credential-x")
        ),
    ] {
        let err = load(&bad).expect_err(&bad).to_string();
        assert!(!err.contains("synthetic-credential"), "{err}");
    }
    // Only a push monitor takes it.
    assert!(
        load(&format!(
            "{MINIMAL}\nkuma_push=true\npush_token='synthetic-credential'"
        ))
        .is_err()
    );
}

/// A Pushover channel's priority, sound and emergency settings, as the API
/// takes them.
#[test]
fn pushover_channel_options_are_validated() {
    let channel = "\n[[channels]]\nname = 'pager'\ntype = 'pushover'\n\
                   token = 'test-token'\nuser = 'test-user'\n";
    for good in [
        "",
        "priority = -1\nsound = 'none'",
        "priority = 2\nretry = 30\nexpire = 600",
        "priority = 2\nrecovery_priority = 0\nretry = 30\nexpire = 600",
        "priority = 1\nrecovery_priority = 2\nretry = 30\nexpire = 10800",
        "recovery_priority = -2",
    ] {
        assert!(load(&format!("{MINIMAL}{channel}{good}")).is_ok(), "{good}");
    }
    for bad in [
        "priority = 3",
        "priority = 2",
        "priority = 2\nretry = 29\nexpire = 600",
        "priority = 2\nretry = 30\nexpire = 10801",
        "retry = 60",
        "sound = ''",
        "recovery_priority = -3",
        "priority = 1\nrecovery_priority = 2",
        "priority = 1\nrecovery_priority = 2\nretry = 30",
        "priority = 2\nrecovery_priority = 0\nexpire = 600",
        "priority = 1\nrecovery_priority = 0\nretry = 30\nexpire = 600",
    ] {
        assert!(load(&format!("{MINIMAL}{channel}{bad}")).is_err(), "{bad}");
    }
}

/// Reminders of a lasting outage: the monitor's own cadence, else the
/// global one; 0 turns them off; never longer than the longest period.
#[test]
fn repeat_alert_secs_falls_back_to_the_global_cadence() {
    let config = load(&format!("{MINIMAL}\nrepeat_alert_secs = 3600")).unwrap();
    assert_eq!(
        config.monitors[0].repeat_alert_secs(&config.alerts),
        Some(3600)
    );
    let config = load(&format!("{MINIMAL}\nrepeat_alert_secs = 0")).unwrap();
    assert_eq!(config.monitors[0].repeat_alert_secs(&config.alerts), None);
    let global = MINIMAL.replace("[server]", "[server]\n[alerts]\nrepeat_alert_secs = 600");
    let config = load(&global).unwrap();
    assert_eq!(
        config.monitors[0].repeat_alert_secs(&config.alerts),
        Some(600)
    );
    let off = load(&format!("{global}\nrepeat_alert_secs = 0")).unwrap();
    assert_eq!(off.monitors[0].repeat_alert_secs(&off.alerts), None);
    assert_eq!(parse(MINIMAL).alerts.repeat_alert_secs, 0);
    assert_eq!(
        parse(MINIMAL).monitors[0].repeat_alert_secs(&parse(MINIMAL).alerts),
        None
    );
    assert!(load(&format!("{MINIMAL}\nrepeat_alert_secs = 99999999")).is_err());
    let too_long = MINIMAL.replace(
        "[server]",
        "[server]\n[alerts]\nrepeat_alert_secs = 99999999",
    );
    assert!(load(&too_long).is_err());
}

#[test]
fn jq_is_compiled_at_load_and_its_options_require_an_expression() {
    for (extra, error) in [
        ("jq='('", "invalid jq"),
        ("jq_expected='true'", "require jq"),
        ("jq_operator='=='", "require jq"),
        (
            "jq='.a'\njq_operator='~'",
            "jq_operator \"~\" is not supported",
        ),
        ("jq='.a'\nmethod='HEAD'", "HEAD"),
    ] {
        let err = load(&format!("{MINIMAL}\n{extra}"))
            .unwrap_err()
            .to_string();
        assert!(err.contains(error), "{extra}: {err}");
    }
    let config = load(&format!(
        "{MINIMAL}\njq='.value | tonumber'\njq_operator='>='\njq_expected='2'"
    ))
    .unwrap();
    let jq = http_spec(&config.monitors[0]).jq.as_ref().unwrap();
    assert_eq!(jq.query.raw(), ".value | tonumber");
    assert_eq!(jq.operator, JqOperator::Ge);
    assert_eq!(jq.expected.as_deref(), Some("2"));
    // Unset, the operator is == and the expected value `true`.
    let config = load(&format!("{MINIMAL}\njq='.ok'")).unwrap();
    let jq = http_spec(&config.monitors[0]).jq.as_ref().unwrap();
    assert_eq!(
        (jq.operator, jq.expected.as_deref()),
        (JqOperator::Eq, None)
    );
}

#[test]
fn rejects_jq_on_tcp() {
    let src = r#"
        [page]
        [server]
        [[monitors]]
        id = "db"
        name = "DB"
        kind = "tcp"
        target = "db.example:5432"
        interval_secs = 60
        jq = ".ok"
    "#;
    let error = load(src).unwrap_err().to_string();
    assert_eq!(error, "monitor db: jq requires an http or mqtt monitor");
}

#[test]
fn mqtt_config_rejects_unbounded_topics_and_unknown_brokers() {
    let prefix = "[page]\n[server]\n[[brokers]]\nname='test'\nurl='mqtt://localhost:1883'\n";
    let monitor = "[[monitors]]\nid='sensor'\nname='Sensor'\nkind='mqtt'\nbroker='test'\ntopic='test/sensor'\ninterval_secs=60\njq='.value >= 0'\nmax_age_secs=120";
    let config = load(&format!("{prefix}{monitor}")).unwrap();
    let MonitorKind::Mqtt(spec) = &config.monitors[0].spec else {
        panic!("an mqtt monitor")
    };
    assert_eq!(
        (spec.broker.as_str(), spec.topic.as_str(), spec.max_age_secs),
        ("test", "test/sensor", Some(120))
    );
    assert!(spec.jq.is_some());
    for (bad, says) in [
        (monitor.replace("test/sensor", "test/#"), "concrete `topic`"),
        (
            monitor.replace("test/sensor", "test/+/x"),
            "concrete `topic`",
        ),
        (
            monitor.replace("broker='test'", "broker='missing'"),
            "unknown broker",
        ),
        (monitor.replace("broker='test'\n", ""), "need a `broker`"),
        (
            monitor.replace("max_age_secs=120", "max_age_secs=0"),
            "max_age_secs",
        ),
        (format!("{monitor}\ntarget='mqtt://x'"), "not a `target`"),
        (
            format!("{monitor}\nnumber_regex='(\\d+)'"),
            "number_regex/proxy",
        ),
    ] {
        let error = load(&format!("{prefix}{bad}")).unwrap_err().to_string();
        assert!(error.contains(says), "{error}");
    }
    // One connection per endpoint and user: a second name for it is refused.
    assert!(
        load(&format!(
            "{prefix}{monitor}\n[[brokers]]\nname='alias'\nurl='mqtt://localhost:1883'"
        ))
        .is_err()
    );
}

#[test]
fn mqtt_brokers_are_validated_and_keys_stay_on_their_kind() {
    let monitor = "[[monitors]]\nid='m'\nname='M'\nkind='mqtt'\nbroker='b'\ntopic='t'\ninterval_secs=60\nkeyword='online'\nkeyword_invert=true\njson_query='$.a'\nmax_body_kb=4";
    let broker =
        |extra: &str| format!("[page]\n[server]\n[[brokers]]\nname='b'\n{extra}\n{monitor}");
    let config = load(&broker(
        "url='mqtts://broker.example:8883'\nusername='u'\npassword='p'",
    ))
    .unwrap();
    assert_eq!(config.brokers[0].keep_alive_secs, 15);
    assert_eq!(config.brokers[0].max_packet_kb, 64);
    // The URL and the password are secrets: never in a Debug of the config.
    assert!(!format!("{config:?}").contains("broker.example"));
    for (extra, says) in [
        ("url='http://broker.example'", "mqtt(s)://"),
        ("url='mqtt://u:p@broker.example'", "credentials go in"),
        ("url='mqtt://broker.example/path'", "mqtt(s)://"),
        (
            "url='mqtt://broker.example'\npassword='p'",
            "password requires username",
        ),
        (
            "url='mqtt://broker.example'\nmax_packet_kb=0",
            "max_packet_kb",
        ),
        (
            "url='mqtt://broker.example'\nkeep_alive_secs=1",
            "keep_alive_secs",
        ),
    ] {
        let error = load(&broker(extra)).unwrap_err().to_string();
        assert!(error.contains(says), "{extra}: {error}");
    }
    // The MQTT keys on another kind are a mistake, said at once.
    let error = load(&format!("{MINIMAL}\ntopic='t'"))
        .unwrap_err()
        .to_string();
    assert!(error.contains("require an mqtt monitor"), "{error}");
}

/// The re-check of an unconfirmed failure: unset by default, at most the
/// interval, and refused on a push monitor, which has no check to repeat.
#[test]
fn retry_interval_secs_is_bounded_by_the_interval_and_refused_on_push() {
    assert_eq!(parse(MINIMAL).monitors[0].retry_interval_secs, None);
    let config = load(&format!("{MINIMAL}\nretry_interval_secs = 10")).unwrap();
    assert_eq!(config.monitors[0].retry_interval_secs, Some(10));
    assert!(load(&format!("{MINIMAL}\nretry_interval_secs = 60")).is_ok());
    for bad in ["retry_interval_secs = 0", "retry_interval_secs = 61"] {
        assert!(load(&format!("{MINIMAL}\n{bad}")).is_err(), "{bad}");
    }
    let push = "[page]\n[server]\n[[monitors]]\nid = 'job'\nname = 'Job'\nkind = 'push'\n\
                allow_unauthenticated = true\ninterval_secs = 3600\nretry_interval_secs = 60\n";
    let err = load(push).unwrap_err().to_string();
    assert!(err.contains("does not apply to a push monitor"), "{err}");
}

#[test]
fn a_certificate_out_of_reach_behind_an_https_proxy_is_said() {
    let warnings = |target: &str, extra: &str| {
        let toml = format!(
            "[page]\n[server]\n[[monitors]]\nid = \"a\"\nname = \"A\"\n\
             target = \"{target}\"\ninterval_secs = 60\n{extra}\n"
        );
        let (loaded, warnings) = captured_warnings(|| load(&toml));
        loaded.expect("config");
        warnings
    };
    let proxy = "proxy = \"https://proxy.example:3129\"";
    let said = warnings("https://example.com", proxy);
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].contains("monitor a: the certificate cannot be read"));
    for (target, extra) in [
        (
            "https://example.com",
            format!("{proxy}\ncheck_cert = false"),
        ),
        ("http://example.com", proxy.to_owned()),
        (
            "https://example.com",
            "proxy = \"http://proxy.example:3128\"".to_owned(),
        ),
    ] {
        assert_eq!(warnings(target, &extra), Vec::<String>::new());
    }
}

/// `toml_src` loads, and these are its warnings.
fn warnings_of(toml_src: &str) -> Vec<String> {
    let (loaded, warnings) = captured_warnings(|| load(toml_src));
    loaded.expect("loads");
    warnings
}

/// A misspelt key in a channel is refused, whatever the channel: read
/// silently, `tokne` on an ntfy topic sent without authentication.
#[test]
fn an_unknown_key_in_a_channel_is_refused() {
    let ntfy = "\n[[channels]]\nname = \"c\"\ntype = \"ntfy\"\nurl = \"https://ntfy.sh/t\"\n";
    load(&format!("{MINIMAL}{ntfy}token = \"tk_x\"\n")).expect("the right key loads");
    let error = format!(
        "{:#}",
        load(&format!("{MINIMAL}{ntfy}tokne = \"tk_x\"\n")).unwrap_err()
    );
    assert!(error.contains("unknown field `tokne`"), "{error}");
}

/// A secret without its quotes is named by its kind, never by its value:
/// the error goes to the log and into an alert.
#[test]
fn an_unquoted_secret_is_not_echoed() {
    let channel = "[page]\n[server]\n[[channels]]\nname = \"c\"\ntype = \"gotify\"\n\
                   url = \"https://gotify.example\"\ntoken = ";
    for value in [
        "1234567890",
        "-1234567890",
        "1234567890.5",
        "abcdef1234567890",
    ] {
        for toml_src in [
            format!("{channel}{value}\n"),
            format!("[page]\n[server]\nauth_token = {value}\n"),
            format!("[page]\n[server]\n[server.group_tokens]\nops = {value}\n"),
        ] {
            let error = format!("{:?}", load(&toml_src).unwrap_err());
            assert!(!error.contains("1234567890"), "{error}");
            let lenient = super::parse_lenient(&toml_src);
            let shown = match &lenient {
                Ok(config) => format!("{:?}", config.issues),
                Err(err) => format!("{err:?}"),
            };
            assert!(!shown.contains("1234567890"), "{shown}");
        }
    }
    let error = format!("{:#}", load(&format!("{channel}12\n")).unwrap_err());
    assert!(error.contains("a string in quotes"), "{error}");
}

/// A syntax error gives its place, not the line.
#[test]
fn a_syntax_error_says_where_without_quoting_the_line() {
    let error = format!(
        "{:#}",
        load("[page]\n[server]\nauth_token = s3cr3t\n").unwrap_err()
    );
    assert!(error.contains("line 3, column 14"), "{error}");
    assert!(!error.contains("s3cr3t"), "{error}");
}

/// No token serves two roles: the holder of the weaker one would have the
/// stronger one's access.
#[test]
fn one_token_never_serves_two_roles() {
    const ONE: &str = "0123456789abcdef";
    const TWO: &str = "fedcba9876543210";
    let push = "[[monitors]]\nid = \"beat\"\nname = \"Beat\"\nkind = \"push\"\n\
                interval_secs = 60\ngroup = \"B\"\npush_token = ";
    let peer = "[health]\nid = \"a\"\n[[peers]]\nid = \"b\"\nname = \"B\"\n\
                expect_every_secs = 60\nlisten_token = ";
    let refused = |server: &str, rest: &str, says: &str| {
        let error = load(&with_tokens(server, rest)).unwrap_err().to_string();
        assert!(error.contains(says), "{error}");
        assert!(!error.contains(ONE), "never quoted: {error}");
    };
    let groups = |a: &str| format!("[server.group_tokens]\nA = \"{a}\"");
    refused(
        &format!("auth_token = \"{ONE}\"\n{}", groups(ONE)),
        "",
        "server.group_tokens[\"A\"]: must differ from server.auth_token",
    );
    refused(
        &format!("view_token = \"{ONE}\"\n{}", groups(ONE)),
        "",
        "must differ from server.view_token",
    );
    refused(
        &format!("{}\nB = \"{ONE}\"", groups(ONE)),
        &format!("{push}\"{TWO}\""),
        "must differ from server.group_tokens[\"B\"]",
    );
    for (rest, label) in [
        (push, "monitor beat: push_token"),
        (peer, "peer b: listen_token"),
    ] {
        refused(
            &format!("auth_token = \"{ONE}\""),
            &format!("{rest}\"{ONE}\""),
            &format!("{label} must differ from server.auth_token"),
        );
    }
    // Apart, everything loads; two monitors may share a producer's token.
    load(&with_tokens(
        &format!("auth_token = \"{ONE}\"\n{}", groups(TWO)),
        &format!(
            "{push}\"abcdefabcdefabcd\"\n{}\"abcdefabcdefabcd\"",
            push.replace("beat", "beat2")
        ),
    ))
    .expect("distinct tokens");
}

#[test]
fn peers_sharing_a_listen_token_are_warned_about() {
    let peer = |id: &str, token: &str| {
        format!(
            "[[peers]]\nid = \"{id}\"\nname = \"{id}\"\nexpect_every_secs = 60\n\
             listen_token = \"{token}\"\n"
        )
    };
    let mesh = |other: &str| {
        format!(
            "{MINIMAL}\n[health]\nid = \"a\"\n{}{}",
            peer("b", "0123456789abcdef"),
            peer("c", other)
        )
    };
    let warnings = warnings_of(&mesh("0123456789abcdef"));
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].starts_with("peer c: its listen_token is peer b's too"),
        "{warnings:?}"
    );
    assert_eq!(warnings_of(&mesh("fedcba9876543210")), [""; 0]);
}

/// A retention of 0 days erased everything at each purge.
#[test]
fn a_retention_of_zero_days_is_refused() {
    let error = load(&web_with("retention_days = 0"))
        .unwrap_err()
        .to_string();
    assert_eq!(error, "monitor web: retention_days must be at least 1");
    let error = load(&format!("[alerts]\ndefault_retention_days = 0\n{MINIMAL}"))
        .unwrap_err()
        .to_string();
    assert_eq!(error, "alerts.default_retention_days must be at least 1");
    load(&web_with("retention_days = 1")).expect("one day is a choice");
}

/// `ping_url` is checked at load like `heartbeat_url`, and never quoted.
#[test]
fn a_ping_url_must_be_an_http_url() {
    let with = |url: &str| {
        format!(
            "{MINIMAL}\n[health]\nid = \"a\"\n[[peers]]\nid = \"b\"\nname = \"B\"\n\
             ping_url = \"{url}\"\n"
        )
    };
    load(&with("https://b.example/api/push/a")).expect("loads");
    for bad in ["not a url", "b.example/secret-id", "ftp://b.example/x", ""] {
        let error = load(&with(bad)).unwrap_err().to_string();
        assert_eq!(error, "peer b: ping_url must be an http(s) URL with a host");
    }
}

/// A scheme is case-insensitive: `HTTP://` is as clear as `http://`.
#[test]
fn an_uppercase_scheme_is_cleartext_too() {
    let mesh = |confirm: bool| {
        format!(
            "{MINIMAL}\n[health]\nid = \"a\"\nconfirm_with_peers = {confirm}\n[[peers]]\n\
             id = \"b\"\nname = \"B\"\nping_url = \"HTTP://b.example/api/push/a\"\n\
             ping_token = \"a-long-enough-ping-token\"\n"
        )
    };
    let error = load(&mesh(true)).unwrap_err().to_string();
    assert!(error.contains("requires an https ping_url"), "{error}");
    let warnings = warnings_of(&mesh(false));
    assert!(warnings[0].contains("cleartext"), "{warnings:?}");
    let warnings = warnings_of(
        "[page]\n[server]\n[[channels]]\nname = \"c\"\ntype = \"slack\"\n\
         webhook_url = \"Http://hooks.example/x\"\n",
    );
    assert!(warnings[0].contains("cleartext"), "{warnings:?}");
}

/// What loads without doing what it says is warned about (and so fails
/// `hora check --strict`).
#[test]
fn settings_without_effect_are_warned_about() {
    let pin = format!("cert_pin = \"{}\"", "ab".repeat(32));
    let http = MINIMAL.replace("https://", "http://");
    let server = |line: &str| MINIMAL.replace("[server]", &format!("[server]\n{line}"));
    let mqtt = "[page]\n[server]\n[health]\nid = \"a\"\n[[peers]]\nid = \"b\"\nname = \"B\"\n\
                ping_url = \"https://b.example/api/push/a\"\nping_token = \"a-long-enough-ping-token\"\n[[brokers]]\nname = \"home\"\n\
                url = \"mqtt://broker.example\"\n[[monitors]]\nid = \"door\"\nname = \"Door\"\n\
                kind = \"mqtt\"\nbroker = \"home\"\ntopic = \"door\"\ninterval_secs = 60\n\
                confirm_with_peers = true\n";
    let window = |id: &str| {
        format!(
            "{MINIMAL}\n[[maintenance]]\ntitle = \"W\"\nstart = \"2026-01-01T00:00:00Z\"\n\
             end = \"2026-01-02T00:00:00Z\"\nmonitors = [\"{id}\"]\n"
        )
    };
    for (toml_src, says) in [
        (
            format!("{http}\n{pin}\n"),
            "monitor web: cert_pin has no effect",
        ),
        (
            web_with(&format!("check_cert = false\n{pin}")),
            "cert_pin has no effect",
        ),
        (window("typo"), "\"typo\" names no monitor"),
        (mqtt.to_owned(), "confirm_with_peers has no effect"),
        (
            format!("{MINIMAL}\n[health]\nid = \"a/b c\"\n"),
            "health.id \"a/b c\"",
        ),
        (
            format!("[alerts]\nfail_threshold = 0\n{MINIMAL}"),
            "alerts.fail_threshold = 0 is read as 1",
        ),
        (
            server("client_ip_header = \"not a header\""),
            "is not a header name",
        ),
        (
            server("allowed_origins = [\"https://app.example/\"]"),
            "matches no browser's Origin",
        ),
        (
            server("allowed_origins = [\"app.example\"]"),
            "matches no browser's Origin",
        ),
        (server("trusted_proxies = 0"), "trusted_proxies = 0"),
        (server("rate_limit_burst = 0"), "rate_limit_burst = 0"),
        (
            server("rate_limit_refill_secs = 0"),
            "rate_limit_refill_secs = 0",
        ),
    ] {
        let warnings = warnings_of(&toml_src);
        assert_eq!(warnings.len(), 1, "{says}: {warnings:?}");
        assert!(warnings[0].contains(says), "{says}: {warnings:?}");
    }
    // What does have an effect says nothing.
    for toml_src in [
        web_with(&pin),
        window("web"),
        window(super::CONFIG_MONITOR_ID),
        server("allowed_origins = [\"https://app.example\", \"http://localhost:3000\", \"*\"]"),
        server("client_ip_header = \"X-Forwarded-For\"\ntrusted_proxies = 2"),
    ] {
        assert_eq!(warnings_of(&toml_src), [""; 0], "{toml_src}");
    }
}

/// A route whose every channel is disabled alerts nobody: said by owner.
#[test]
fn a_route_to_disabled_channels_only_is_warned_about() {
    let toml_src = format!(
        "{}[[channels]]\nname = \"ok\"\ntype = \"webhook\"\nurl = \"https://h.example/x\"\n\
         [[channels]]\nname = \"off\"\ntype = \"webhook\"\nurl = \"\"\n",
        web_with("notify = [\"off\"]")
    );
    let warnings = warnings_of(&toml_src);
    assert!(
        warnings
            .iter()
            .any(|w| w == "monitor web: every channel in notify is disabled, nobody is alerted"),
        "{warnings:?}"
    );
    let both = toml_src.replace("[\"off\"]", "[\"off\", \"ok\"]");
    assert_eq!(warnings_of(&both).len(), 1, "the channel's own only");
}

#[test]
fn a_tcp_target_needs_a_real_port() {
    let tcp = |port: &str| {
        format!(
            "[page]\n[server]\n[[monitors]]\nid = \"db\"\nname = \"DB\"\nkind = \"tcp\"\n\
             target = \"db.lan:{port}\"\ninterval_secs = 60\n"
        )
    };
    load(&tcp("5432")).expect("loads");
    let error = load(&tcp("0")).unwrap_err().to_string();
    assert!(error.contains("the port 1 to 65535"), "{error}");
}
