//! Import monitors from an Uptime Kuma backup JSON.
//!
//! Uptime Kuma exports monitors as a JSON file with a `monitorList` array.
//! This module converts those monitors into Hora TOML configuration format,
//! printed to stdout by `hora import kuma <file>` for review.
//!
//! # What maps
//!
//! | Uptime Kuma                          | Hora                            |
//! |--------------------------------------|---------------------------------|
//! | `http`, `keyword`, `json-query`      | `kind = "http"` (+ assertions)  |
//! | `port`                               | `kind = "tcp"`                  |
//! | `ping`                               | `kind = "icmp"`                 |
//! | `dns`                                | `kind = "dns"`                  |
//! | `push`                               | `kind = "push"`                 |
//! | `group` type + `parent`              | `group = "<name>"` (display)    |
//! | `keyword` / `invertKeyword`          | `keyword` / `keyword_invert`    |
//! | `jsonPath` / `expectedValue`         | `json_query` / `json_expected`  |
//! | `interval`, `timeout`                | `interval_secs`, `timeout_secs` |
//! | `headers` (JSON string)              | `headers = { ... }`             |
//! | `accepted_statuscodes`               | `expected_status`               |
//! | `method` `HEAD`                      | `method = "HEAD"`               |
//! | `maxretries`                         | `fail_threshold` (retries + 1)  |
//! | `retryInterval` (with retries)       | `retry_interval_secs`           |
//! | `expiryNotification = false`         | `check_cert = false`            |
//! | `ignoreTls = true`                   | `ignore_tls = true`             |
//! | `dnsResolveType` / `dnsResolveServer`| `dns_record` / `dns_resolver`   |
//! | `pushToken`                          | `push_token` + `kuma_push`      |
//!
//! # What does not
//!
//! Nothing is left out silently, and what comes out loads:
//!
//! - a monitor type with no Hora equivalent (`docker`, `mqtt`, `postgres`,
//!   `grpc-keyword`, `real-browser`...) is a one-line comment;
//! - a monitor that would not do what it did in Kuma - paused, or in upside
//!   down mode, which Hora does not have - and one Hora would refuse (a `CAA`
//!   record, a missing host) is converted, but commented out with the reason;
//! - a setting with no counterpart (`maxredirects`, `body`, `authMethod`,
//!   `proxyId`, `resendInterval`, a `JSONata` expression that is not a plain
//!   path, a status-code range that is not a whole class...) is a comment in
//!   its monitor;
//! - what no monitor keeps (notification channels, tags) is said once, at the
//!   top.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::Value;
use serde_json_path::JsonPath;

use crate::config::MIN_TOKEN_CHARS;

/// Kuma's defaults for two settings Hora has no key for: only another value
/// is worth a comment.
const KUMA_MAX_REDIRECTS: u64 = 10;
const KUMA_PACKET_SIZE: u64 = 56;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct KumaBackup {
    #[serde(default)]
    monitor_list: Vec<Value>,
}

/// The settings of one Kuma monitor. Read by hand rather than derived: Kuma's
/// types vary between versions (a decimal timeout, `1` for `true`, a number
/// where a text is expected), and one odd value must not fail the whole
/// import.
struct KumaMonitor<'a>(&'a Value);

impl KumaMonitor<'_> {
    fn get(&self, key: &str) -> Option<&Value> {
        self.0.get(key).filter(|value| !value.is_null())
    }

    /// A non-empty text, or a scalar as text.
    fn text(&self, key: &str) -> Option<String> {
        self.get(key)
            .and_then(scalar)
            .filter(|text| !text.is_empty())
    }

    /// A positive number, rounded up to a whole one: Hora counts in seconds,
    /// and a timeout must not get shorter.
    fn whole(&self, key: &str) -> Option<u64> {
        let value = self.get(key)?;
        let number = value
            .as_f64()
            .or_else(|| value.as_str()?.trim().parse().ok())
            .filter(|number: &f64| number.is_finite() && *number > 0.0)?;
        format!("{:.0}", number.ceil()).parse().ok()
    }

    fn port(&self) -> Option<u16> {
        self.whole("port").and_then(|port| u16::try_from(port).ok())
    }

    fn flag(&self, key: &str) -> Option<bool> {
        match self.get(key)? {
            Value::Bool(flag) => Some(*flag),
            Value::Number(number) => Some(number.as_f64() != Some(0.0)),
            _ => None,
        }
    }

    fn id(&self, key: &str) -> Option<i64> {
        self.get(key)?.as_i64()
    }

    fn name(&self) -> String {
        self.text("name").unwrap_or_default()
    }

    fn monitor_type(&self) -> String {
        self.text("type").unwrap_or_default()
    }

    fn is_group(&self) -> bool {
        self.monitor_type() == "group"
    }

    /// Whether Kuma does not run it: paused itself, or in a paused group (at
    /// any depth).
    fn is_paused(&self, groups: &HashMap<i64, KumaMonitor>) -> bool {
        let mut seen = HashSet::new();
        let mut monitor = self;
        loop {
            if monitor.flag("active") == Some(false) {
                return true;
            }
            // `seen`: a hand-edited file may hold a loop.
            let Some(parent) = monitor.id("parent").filter(|parent| seen.insert(*parent)) else {
                return false;
            };
            let Some(group) = groups.get(&parent) else {
                return false;
            };
            monitor = group;
        }
    }
}

/// A string, number or boolean as text.
fn scalar(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        Value::Null | Value::Array(_) | Value::Object(_) => None,
    }
}

/// Convert an Uptime Kuma backup JSON to Hora TOML configuration.
///
/// # Errors
///
/// Returns an error if the JSON is invalid.
pub fn convert_kuma_to_hora(json_str: &str) -> Result<String> {
    let backup: KumaBackup =
        serde_json::from_str(json_str).context("failed to parse Uptime Kuma backup JSON")?;

    // First pass: Kuma "group" monitors are folders; children reference them
    // through `parent` and map onto Hora's display groups.
    let groups: HashMap<i64, KumaMonitor> = backup
        .monitor_list
        .iter()
        .map(KumaMonitor)
        .filter(KumaMonitor::is_group)
        .filter_map(|group| group.id("id").map(|id| (id, group)))
        .collect();

    let converted = convert_all(&backup, &groups, false);
    // Each entry loads on its own. What two of them may not have in common (a
    // Kuma token that is another's id) shows only together: then each is tried
    // with the ones before it, which is slower.
    Ok(match refusal(&converted) {
        None => converted,
        Some(_) => convert_all(&backup, &groups, true),
    })
}

fn convert_all(backup: &KumaBackup, groups: &HashMap<i64, KumaMonitor>, together: bool) -> String {
    let mut out = String::new();
    out.push_str(
        "# Imported from Uptime Kuma\n# Review and adjust as needed\n\
         # Not imported: notification channels (add your [[channels]]), tags, status pages\n\n",
    );

    // Kuma names need not be unique, Hora ids must be: a clash gets a numeric
    // suffix instead of producing a config that fails validation.
    let mut ids = HashSet::new();
    let mut kuma_tokens = HashSet::new();
    for (idx, monitor) in backup.monitor_list.iter().map(KumaMonitor).enumerate() {
        if monitor.is_group() {
            continue; // Folders become `group = "..."` on their children.
        }
        convert_monitor(
            &mut out,
            &monitor,
            idx,
            groups,
            &mut ids,
            &mut kuma_tokens,
            together,
        );
    }
    out
}

fn convert_monitor(
    out: &mut String,
    monitor: &KumaMonitor,
    idx: usize,
    groups: &HashMap<i64, KumaMonitor>,
    ids: &mut HashSet<String>,
    kuma_tokens: &mut HashSet<String>,
    together: bool,
) {
    let (name, monitor_type) = (monitor.name(), monitor.monitor_type());
    // Anything we cannot probe becomes a comment instead of a half valid
    // entry: emitting `kind = "http"` without a target would make the whole
    // generated file fail validation.
    let Some(kind) = kind_for(&monitor_type) else {
        // `{:?}` escapes newlines and control characters, which would
        // otherwise end the comment and inject a line into the file.
        let _ = writeln!(
            out,
            "# Skipped {name:?}: unsupported Uptime Kuma type {monitor_type:?}\n"
        );
        return;
    };
    let id = unique_id(&sanitize_id(&name, idx), ids);
    let block = monitor_block(monitor, &monitor_type, kind, &id, groups, kuma_tokens);

    let why_not = if monitor.is_paused(groups) {
        Some("paused in Uptime Kuma; uncomment to monitor it".to_owned())
    } else if monitor.flag("upsideDown") == Some(true) {
        Some(
            "it was in upside down mode, which Hora does not have: it would alert when the \
             target answers"
                .to_owned(),
        )
    } else {
        let before = if together { out.as_str() } else { "" };
        refusal(&format!("{before}{block}")).map(|err| format!("Hora refuses it as it is: {err:?}"))
    };
    match why_not {
        None => out.push_str(&block),
        Some(reason) => {
            let _ = writeln!(out, "# Commented out {name:?}: {reason}");
            for line in block.lines() {
                let _ = writeln!(out, "# {line}");
            }
        }
    }
    out.push('\n');
}

/// Why the loader would refuse these monitors, if it would: one such
/// entry keeps the whole generated file from loading.
fn refusal(block: &str) -> Option<String> {
    // The loader's warnings are for the file once reviewed, not for this.
    let quiet = tracing::subscriber::NoSubscriber::default();
    tracing::subscriber::with_default(quiet, || {
        crate::config::parse(&format!("[page]\n[server]\n{block}"))
    })
    .err()
    .map(|err| format!("{err:#}"))
}

fn monitor_block(
    monitor: &KumaMonitor,
    monitor_type: &str,
    kind: &str,
    id: &str,
    groups: &HashMap<i64, KumaMonitor>,
    kuma_tokens: &mut HashSet<String>,
) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "[[monitors]]\nid = {}", toml_string(id));
    let _ = writeln!(out, "name = {}", toml_string(&monitor.name()));
    let _ = writeln!(out, "kind = \"{kind}\"");
    if let Some(group) = monitor.id("parent").and_then(|parent| groups.get(&parent)) {
        let _ = writeln!(out, "group = {}", toml_string(&group.name()));
    }
    if let Some(description) = monitor.text("description") {
        let _ = writeln!(out, "# {description:?}");
    }
    let hostname = monitor.text("hostname");
    match kind {
        "http" => convert_http(&mut out, monitor, monitor_type),
        "tcp" => {
            if let (Some(hostname), Some(port)) = (&hostname, monitor.port()) {
                let target = host_port(hostname, port);
                let _ = writeln!(out, "target = {}", toml_string(&target));
            }
        }
        "icmp" => {
            if let Some(hostname) = &hostname {
                let _ = writeln!(out, "target = {}", toml_string(hostname));
            }
            if let Some(size) = monitor
                .whole("packetSize")
                .filter(|&size| size != KUMA_PACKET_SIZE)
            {
                let _ = writeln!(out, "# packetSize {size} not supported");
            }
        }
        "dns" => convert_dns(&mut out, monitor),
        "push" => convert_push(&mut out, monitor, id, kuma_tokens),
        _ => {}
    }
    convert_cadence(&mut out, monitor, kind);
    out
}

fn convert_push(
    out: &mut String,
    monitor: &KumaMonitor,
    id: &str,
    kuma_tokens: &mut HashSet<String>,
) {
    // Hora refuses a push monitor without a token of at least
    // MIN_TOKEN_CHARS: a Kuma token that is too short (or absent)
    // becomes the explicit opt-out, so the result still loads and
    // says what is left to do.
    match monitor.text("pushToken") {
        Some(token) if token.chars().count() >= MIN_TOKEN_CHARS => {
            let _ = writeln!(out, "push_token = {}", toml_string(&token));
            // The producers keep the URL Kuma handed them, the token
            // in the path: Hora finds a monitor by it only when it is
            // URL-safe and no other monitor's.
            let url_safe = token
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
            if url_safe && kuma_tokens.insert(token) {
                let _ = writeln!(out, "kuma_push = true  # also /api/push/<push_token>");
            }
        }
        _ => {
            let _ = writeln!(
                out,
                "# push_token = \"...\"  # set a token of {MIN_TOKEN_CHARS}+ characters, \
                 then remove the next line"
            );
            let _ = writeln!(out, "allow_unauthenticated = true");
        }
    }
    let _ = writeln!(out, "# heartbeats go to /api/push/{id}");
}

/// How often the monitor runs, and what it takes to alert.
fn convert_cadence(out: &mut String, monitor: &KumaMonitor, kind: &str) {
    let interval = monitor.whole("interval").unwrap_or(60);
    let _ = writeln!(out, "interval_secs = {interval}");
    if let Some(timeout) = monitor.whole("timeout") {
        let _ = writeln!(out, "timeout_secs = {timeout}");
    }
    // Kuma's backups spell this `maxretries` (a database column name);
    // accept the camelCase form too.
    if let Some(retries) = monitor
        .whole("maxretries")
        .or_else(|| monitor.whole("maxRetries"))
        .map(|retries| u32::try_from(retries).unwrap_or(u32::MAX))
    {
        // Kuma marks a monitor down once its retries are spent: the first
        // failure and each retry are that many failed checks in a row. Left
        // out at 0, where Hora's default (three) is the safer reading of a
        // setting nobody chose.
        let _ = writeln!(
            out,
            "fail_threshold = {}  # maxretries was {retries} in Kuma",
            retries.saturating_add(1),
        );
        // Kuma's retries ran this far apart. Only kept when it is sooner
        // than the interval (the same otherwise, and more is refused), and
        // never on a push monitor, which has no check to run again.
        match monitor.whole("retryInterval") {
            Some(retry) if kind != "push" && retry < interval => {
                let _ = writeln!(out, "retry_interval_secs = {retry}");
            }
            Some(retry) if retry != interval => {
                let _ = writeln!(
                    out,
                    "# retryInterval {retry} not supported here: retries run every interval_secs"
                );
            }
            _ => {}
        }
    }
    if let Some(resend) = monitor.whole("resendInterval") {
        let _ = writeln!(
            out,
            "# resendInterval was {resend} (failed checks between reminders): see repeat_alert_secs"
        );
    }
}

fn convert_http(out: &mut String, monitor: &KumaMonitor, monitor_type: &str) {
    let url = monitor.text("url");
    if let Some(url) = &url {
        let _ = writeln!(out, "target = {}", toml_string(url));
    }
    let asserts_body = convert_assertion(out, monitor, monitor_type);
    // Kuma's default is the 2xx range, which is also Hora's and needs no
    // line. Kuma offers whole classes (`200-299`) and single codes, which is
    // what `expected_status` takes; any other range has no equivalent.
    let codes: Vec<String> = monitor
        .get("accepted_statuscodes")
        .and_then(Value::as_array)
        .map_or_else(Vec::new, |codes| codes.iter().filter_map(scalar).collect());
    if codes != ["200-299"] && !codes.is_empty() {
        match codes
            .iter()
            .map(|code| kuma_status(code))
            .collect::<Option<Vec<_>>>()
            .as_deref()
        {
            // A single entry keeps the scalar form.
            Some([single]) => {
                let _ = writeln!(out, "expected_status = {single}");
            }
            Some(entries) => {
                let _ = writeln!(out, "expected_status = [{}]", entries.join(", "));
            }
            None => {
                let _ = writeln!(out, "# accepted_statuscodes {codes:?} not supported");
            }
        }
    }
    // HEAD maps; GET is the default and needs no line. Anything else would
    // be sent as a GET, which is another check: said, not done silently.
    if let Some(method) = monitor.text("method").as_deref().map(str::trim) {
        if method.eq_ignore_ascii_case("HEAD") {
            // Hora refuses a body assertion on a HEAD (its answer has no
            // body): such a monitor stays a GET, which the assertion needs.
            if asserts_body {
                let _ = writeln!(
                    out,
                    "# method HEAD not kept: the body assertion above needs a GET"
                );
            } else {
                let _ = writeln!(out, "method = \"HEAD\"");
            }
        } else if !method.is_empty() && !method.eq_ignore_ascii_case("GET") {
            let _ = writeln!(
                out,
                "# method {method:?} not supported (GET or HEAD, no request body): \
                 this monitor sends a GET"
            );
        }
    }
    if monitor.text("body").is_some() {
        let _ = writeln!(out, "# body not kept: Hora sends no request body");
    }
    convert_headers(out, monitor);
    if let Some(method) = monitor
        .text("authMethod")
        .filter(|method| !method.eq_ignore_ascii_case("none"))
    {
        let _ = writeln!(
            out,
            "# authMethod {method:?} not kept: credentials go in headers (Authorization)"
        );
    }
    if monitor.get("proxyId").is_some() {
        let _ = writeln!(out, "# proxyId not kept: set proxy = \"http://...\"");
    }
    // 0 is a value of its own here: Kuma then judges the redirect itself.
    if let Some(redirects) = monitor
        .get("maxredirects")
        .and_then(Value::as_u64)
        .filter(|&redirects| redirects != KUMA_MAX_REDIRECTS)
    {
        let _ = writeln!(
            out,
            "# maxredirects {redirects} not supported: up to 10 are followed, none when \
             expected_status holds a 3xx"
        );
    }
    if monitor.flag("expiryNotification") == Some(false)
        && url.is_some_and(|url| url.starts_with("https://"))
    {
        let _ = writeln!(out, "check_cert = false");
    }
    if monitor.flag("ignoreTls") == Some(true) {
        let _ = writeln!(out, "ignore_tls = true");
    }
}

/// The body assertion of a `keyword` or `json-query` monitor; whether there
/// is one. Kuma keeps the fields of the types a monitor had before and ignores
/// them, so a plain `http` monitor that holds a keyword does not check it.
fn convert_assertion(out: &mut String, monitor: &KumaMonitor, monitor_type: &str) -> bool {
    let mut asserts = false;
    if let Some(keyword) = monitor.text("keyword") {
        if monitor_type == "keyword" {
            asserts = true;
            let _ = writeln!(out, "keyword = {}", toml_string(&keyword));
            if monitor.flag("invertKeyword") == Some(true) {
                let _ = writeln!(out, "keyword_invert = true");
            }
        } else {
            let _ = writeln!(
                out,
                "# keyword {keyword:?} not kept: Kuma ignores it on a {monitor_type:?} monitor"
            );
        }
    }
    let path = monitor.text("jsonPath");
    if monitor_type != "json-query" {
        // `$` is what Kuma fills in by itself.
        if let Some(path) = path.filter(|path| path != "$") {
            let _ = writeln!(
                out,
                "# jsonPath {path:?} not kept: Kuma ignores it on a {monitor_type:?} monitor"
            );
        }
        return asserts;
    }
    let path = path.unwrap_or_else(|| "$".to_owned());
    let Some(query) = json_query(&path) else {
        let _ = writeln!(
            out,
            "# jsonPath {path:?} not converted: Kuma's is a JSONata expression, Hora's a \
             JSONPath; until json_query or jq is set, only the status is checked"
        );
        return asserts;
    };
    if query != path {
        let _ = writeln!(out, "# jsonPath was {path:?} (JSONata) in Kuma");
    }
    let _ = writeln!(out, "json_query = {}", toml_string(&query));
    let expected = monitor.text("expectedValue");
    match (monitor.text("jsonPathOperator").as_deref(), expected) {
        (None | Some("=="), Some(expected)) => {
            let _ = writeln!(out, "json_expected = {}", toml_string(&expected));
        }
        (Some(operator), Some(expected)) if operator != "==" => {
            let _ = writeln!(
                out,
                "# jsonPathOperator {operator:?} {expected:?} not converted: the query only has \
                 to match something; use jq, jq_operator and jq_expected"
            );
        }
        _ => {}
    }
    true
}

/// Kuma's `JSONata` expression as a `JSONPath`, when it is a plain path: one
/// already spelled from the root (`$.status`), or names and indexes
/// (`data.items[0].status`, `` data.`content-type` ``). `None` for anything
/// else `JSONata` can say.
fn json_query(expression: &str) -> Option<String> {
    let expression = expression.trim();
    if expression.starts_with('$') {
        return JsonPath::parse(expression)
            .is_ok()
            .then(|| expression.to_owned());
    }
    let mut query = String::from("$");
    let mut rest = expression;
    loop {
        let name = if let Some(quoted) = rest.strip_prefix('`') {
            let (name, after) = quoted.split_once('`')?;
            rest = after;
            name
        } else {
            let end = rest
                .find(|c: char| !c.is_alphanumeric() && c != '_')
                .unwrap_or(rest.len());
            let (name, after) = rest.split_at(end);
            // A number is a number in JSONata, and these are operators.
            if name.starts_with(|c: char| c.is_ascii_digit())
                || matches!(name, "" | "and" | "or" | "in" | "true" | "false" | "null")
            {
                return None;
            }
            rest = after;
            name
        };
        let _ = write!(query, "[{}]", Value::String(name.to_owned()));
        while let Some(index) = rest.strip_prefix('[') {
            let (index, after) = index.split_once(']')?;
            let index: i32 = index.trim().parse().ok()?;
            let _ = write!(query, "[{index}]");
            rest = after;
        }
        if rest.is_empty() {
            break;
        }
        rest = rest.strip_prefix('.')?;
    }
    // Said the usual way when every name allows it: `$.data.items[0]`.
    let dotted = query.replace("[\"", ".").replace("\"]", "");
    [dotted, query]
        .into_iter()
        .find(|query| JsonPath::parse(query).is_ok())
}

/// The custom headers, a JSON object *as a string* in Kuma's backups.
fn convert_headers(out: &mut String, monitor: &KumaMonitor) {
    let Some(raw) = monitor.get("headers") else {
        return;
    };
    let parsed = match raw {
        Value::String(text) if text.trim().is_empty() => return,
        Value::String(text) => serde_json::from_str(text).unwrap_or(Value::Null),
        other => other.clone(),
    };
    let Value::Object(headers) = parsed else {
        let _ = writeln!(out, "# headers not kept: not a JSON object");
        return;
    };
    let mut rendered = Vec::new();
    for (name, value) in &headers {
        match scalar(value) {
            Some(value) => {
                rendered.push(format!("{} = {}", toml_string(name), toml_string(&value)));
            }
            None => {
                let _ = writeln!(out, "# header {name:?} not kept: its value is not a text");
            }
        }
    }
    rendered.sort();
    if !rendered.is_empty() {
        let _ = writeln!(out, "headers = {{ {} }}", rendered.join(", "));
    }
}

/// One Kuma `accepted_statuscodes` entry as an `expected_status` entry in
/// TOML: a code as a number, a whole class (`200-299`) as `"2xx"`. `None`
/// for anything else.
fn kuma_status(entry: &str) -> Option<String> {
    let entry = entry.trim();
    if let Ok(code) = entry.parse::<u16>() {
        return (100..=599).contains(&code).then(|| code.to_string());
    }
    let (first, last) = entry.split_once('-')?;
    let (first, last) = (
        first.trim().parse::<u16>().ok()?,
        last.trim().parse::<u16>().ok()?,
    );
    ((1..=5).contains(&(first / 100)) && first % 100 == 0 && last == first + 99)
        .then(|| format!("\"{}xx\"", first / 100))
}

fn convert_dns(out: &mut String, monitor: &KumaMonitor) {
    if let Some(hostname) = monitor.text("hostname") {
        let _ = writeln!(out, "target = {}", toml_string(&hostname));
    }
    if let Some(record) = monitor.text("dns_resolve_type") {
        let _ = writeln!(out, "dns_record = {}", toml_string(&record));
    }
    // Kuma accepts a comma-separated list; Hora takes one resolver, by IP.
    let servers = monitor.text("dns_resolve_server").unwrap_or_default();
    let mut servers = servers.split(',').map(str::trim).filter(|s| !s.is_empty());
    if let Some(server) = servers.next() {
        let resolver = host_port(server, monitor.port().unwrap_or(53));
        if server.parse::<std::net::IpAddr>().is_ok() {
            let _ = writeln!(out, "dns_resolver = {}", toml_string(&resolver));
        } else {
            let _ = writeln!(
                out,
                "# dns_resolver {resolver:?} not supported: Hora needs the resolver's IP address"
            );
        }
    }
    let others: Vec<&str> = servers.collect();
    if !others.is_empty() {
        let _ = writeln!(
            out,
            "# other resolvers not kept: {others:?} (Hora asks one)"
        );
    }
}

/// `host:port`, with an IPv6 literal bracketed (`[2606:4700::1111]:53`), the
/// only form Hora's `host:port` fields accept for it.
fn host_port(host: &str, port: u16) -> String {
    if host.parse::<std::net::Ipv6Addr>().is_ok() {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// Map an Uptime Kuma monitor type onto a Hora monitor kind.
fn kind_for(kuma_type: &str) -> Option<&'static str> {
    match kuma_type {
        "http" | "keyword" | "json-query" => Some("http"),
        "port" => Some("tcp"),
        "ping" => Some("icmp"),
        "dns" => Some("dns"),
        "push" => Some("push"),
        _ => None,
    }
}

fn sanitize_id(name: &str, idx: usize) -> String {
    let mut id = String::with_capacity(name.len());
    for c in name.to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            id.push(c);
        } else if !id.ends_with('-') {
            // Collapse every run of non-alphanumerics into a single dash.
            id.push('-');
        }
    }
    let id = id.trim_matches('-');
    if id.is_empty() {
        format!("monitor-{idx}")
    } else {
        id.to_owned()
    }
}

/// `id`, or `id-2`, `id-3`... - the first not already taken.
fn unique_id(id: &str, taken: &mut HashSet<String>) -> String {
    let mut candidate = id.to_owned();
    let mut suffix = 2;
    while taken.contains(&candidate) {
        candidate = format!("{id}-{suffix}");
        suffix += 1;
    }
    taken.insert(candidate.clone());
    candidate
}

/// A TOML string literal, quotes included, rendered by the `toml` serializer:
/// every character a hand-rolled escaper could miss (control characters,
/// lone quotes, backslashes) comes out valid.
fn toml_string(text: &str) -> String {
    // What the loader would read as something else: `${NAME}` as a variable,
    // `$$` as `$`. A lone `$` (a JSON path) means itself.
    let mut escaped = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('$') {
        escaped.push_str(&rest[..at]);
        let after = rest[at..].trim_start_matches('$');
        let run = &rest[at..rest.len() - after.len()];
        escaped.push_str(run);
        if run.len() > 1 || after.starts_with('{') {
            escaped.push_str(run);
        }
        rest = after;
    }
    escaped.push_str(rest);
    toml::Value::String(escaped).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sanitize_id() {
        assert_eq!(sanitize_id("My Monitor", 0), "my-monitor");
        assert_eq!(sanitize_id("API / Health", 1), "api-health");
        assert_eq!(sanitize_id("", 2), "monitor-2");
        assert_eq!(sanitize_id("!!!", 3), "monitor-3");
    }

    #[test]
    fn test_convert_basic_http() {
        let json = r#"{
            "monitorList": [
                {
                    "name": "Example",
                    "type": "http",
                    "url": "https://example.com",
                    "interval": 60,
                    "timeout": 20
                }
            ]
        }"#;

        let toml = convert_kuma_to_hora(json).unwrap();
        assert!(toml.contains("id = \"example\""));
        assert!(toml.contains("kind = \"http\""));
        assert!(toml.contains("target = \"https://example.com\""));
        assert!(toml.contains("timeout_secs = 20"));
    }

    #[test]
    fn test_ignore_tls_carries_over() {
        let json = r#"{
            "monitorList": [
                {
                    "name": "Router",
                    "type": "http",
                    "url": "https://192.0.2.10:8443/",
                    "ignoreTls": true
                },
                {
                    "name": "Site",
                    "type": "http",
                    "url": "https://example.com",
                    "ignoreTls": false
                }
            ]
        }"#;

        let toml = convert_kuma_to_hora(json).unwrap();
        assert_eq!(toml.matches("ignore_tls = true").count(), 1);
        crate::config::parse(&format!("[page]\n[server]\n{toml}"))
            .expect("the converted monitors load");
    }

    #[test]
    fn test_convert_tcp() {
        let json = r#"{
            "monitorList": [
                {
                    "name": "Database",
                    "type": "port",
                    "hostname": "db.example.com",
                    "port": 5432,
                    "interval": 30
                }
            ]
        }"#;

        let toml = convert_kuma_to_hora(json).unwrap();
        assert!(toml.contains("kind = \"tcp\""));
        assert!(toml.contains("target = \"db.example.com:5432\""));
    }

    #[test]
    fn test_convert_dns_and_push() {
        let json = r#"{
            "monitorList": [
                {
                    "name": "DNS",
                    "type": "dns",
                    "hostname": "example.com",
                    "port": 53,
                    "dns_resolve_type": "A",
                    "dns_resolve_server": "1.1.1.1"
                },
                {
                    "name": "Backup job",
                    "type": "push",
                    "pushToken": "abc123abc123abc123abc123"
                },
                {
                    "name": "Same token",
                    "type": "push",
                    "pushToken": "abc123abc123abc123abc123"
                },
                {
                    "name": "Short token",
                    "type": "push",
                    "pushToken": "abc123"
                }
            ]
        }"#;

        let toml = convert_kuma_to_hora(json).unwrap();
        assert!(toml.contains("kind = \"dns\""));
        assert!(toml.contains("dns_record = \"A\""));
        assert!(toml.contains("dns_resolver = \"1.1.1.1:53\""));
        assert!(toml.contains("kind = \"push\""));
        assert!(toml.contains("push_token = \"abc123abc123abc123abc123\""));
        // A token Hora would refuse becomes the explicit opt-out, and the
        // result loads.
        assert!(!toml.contains("push_token = \"abc123\""));
        assert_eq!(toml.matches("allow_unauthenticated = true").count(), 1);
        // Kuma's URL keeps working, for the first monitor on a token only.
        assert_eq!(toml.matches("kuma_push = true").count(), 1);
        crate::config::parse(&format!("[page]\n[server]\n{toml}"))
            .expect("the converted monitors load");
    }

    #[test]
    fn test_convert_json_query_and_status() {
        let json = r#"{
            "monitorList": [
                {
                    "name": "API health",
                    "type": "json-query",
                    "url": "https://api.example.com/health",
                    "jsonPath": "$.status",
                    "expectedValue": "ok",
                    "accepted_statuscodes": ["503"],
                    "headers": "{\"Authorization\": \"Bearer x\"}"
                }
            ]
        }"#;

        let toml = convert_kuma_to_hora(json).unwrap();
        assert!(toml.contains("kind = \"http\""));
        assert!(toml.contains("json_query = \"$.status\""));
        assert!(toml.contains("json_expected = \"ok\""));
        assert!(toml.contains("expected_status = 503"));
        assert!(toml.contains(r#"headers = { "Authorization" = "Bearer x" }"#));
    }

    /// Kuma's accepted status codes, method and retries become the keys
    /// that mean the same here, and the result loads.
    #[test]
    fn statuses_method_and_retries_map_onto_the_monitor() {
        let json = r#"{
            "monitorList": [
                {
                    "name": "Private API",
                    "type": "http",
                    "url": "https://api.example.com/",
                    "method": "HEAD",
                    "maxretries": 1,
                    "interval": 60,
                    "retryInterval": 20,
                    "accepted_statuscodes": ["200-299", "401"]
                },
                {
                    "name": "Classes",
                    "type": "http",
                    "url": "https://classes.example.com/",
                    "method": "GET",
                    "retryInterval": 20,
                    "accepted_statuscodes": ["300-399", "200"]
                },
                {
                    "name": "Form",
                    "type": "http",
                    "url": "https://form.example.com/",
                    "method": "POST",
                    "accepted_statuscodes": ["301-302"]
                },
                {
                    "name": "Keyword",
                    "type": "keyword",
                    "url": "https://kw.example.com/",
                    "method": "HEAD",
                    "keyword": "ok"
                }
            ]
        }"#;

        let toml = convert_kuma_to_hora(json).unwrap();
        assert!(toml.contains("expected_status = [\"2xx\", 401]"), "{toml}");
        assert!(toml.contains("expected_status = [\"3xx\", 200]"), "{toml}");
        assert_eq!(toml.matches("method = \"HEAD\"").count(), 1, "{toml}");
        assert!(
            toml.contains("fail_threshold = 2  # maxretries was 1 in Kuma"),
            "{toml}"
        );
        // Kuma only retried with retries: one retry interval is kept.
        assert_eq!(
            toml.matches("retry_interval_secs = 20").count(),
            1,
            "{toml}"
        );
        // What has no equivalent is said, never approximated.
        assert!(
            toml.contains("# accepted_statuscodes [\"301-302\"] not supported"),
            "{toml}"
        );
        assert!(toml.contains("# method \"POST\" not supported"), "{toml}");
        assert!(toml.contains("# method HEAD not kept"), "{toml}");

        let config = crate::config::parse(&format!("[page]\n[server]\n{toml}"))
            .expect("the converted monitors load");
        assert_eq!(config.fail_threshold("private-api"), 2, "{toml}");
        assert_eq!(config.fail_threshold("classes"), 3);
        let api = config.monitors.iter().find(|m| m.id == "private-api");
        assert_eq!(api.and_then(|m| m.retry_interval_secs), Some(20));
    }

    #[test]
    fn test_groups_map_to_display_groups() {
        let json = r#"{
            "monitorList": [
                {"id": 7, "name": "Backend", "type": "group"},
                {
                    "id": 8,
                    "name": "API",
                    "type": "http",
                    "parent": 7,
                    "url": "https://api.example.com"
                }
            ]
        }"#;

        let toml = convert_kuma_to_hora(json).unwrap();
        assert!(toml.contains("group = \"Backend\""), "{toml}");
        // The folder itself is not emitted as a monitor.
        assert!(!toml.contains("name = \"Backend\""));
    }

    #[test]
    fn test_unsupported_type_is_commented_out() {
        let json = r#"{
            "monitorList": [
                {"name": "Container", "type": "docker"}
            ]
        }"#;

        let toml = convert_kuma_to_hora(json).unwrap();
        assert!(toml.contains("# Skipped \"Container\""));
        assert!(!toml.contains("\nkind = "));
    }

    /// Entries that load one by one and not together, and text that reads as a
    /// variable.
    #[test]
    fn the_file_as_a_whole_loads() {
        let toml = convert_kuma_to_hora(
            r#"{"monitorList": [
                {"id": 1, "name": "Backup ${HOME} $$", "type": "push",
                 "pushToken": "abcdefghijklmnopqrstuvwxyz"},
                {"id": 2, "name": "abcdefghijklmnopqrstuvwxyz", "type": "push",
                 "pushToken": "0123456789012345678901234567"}
            ]}"#,
        )
        .expect("converted");
        let config = crate::config::parse(&format!("[page]\n[server]\n{toml}"))
            .unwrap_or_else(|err| panic!("{err:#}\n{toml}"));
        assert_eq!(config.monitors[0].name, "Backup ${HOME} $$");
        assert_eq!(
            config.monitors.len(),
            1,
            "the clash is commented out: {toml}"
        );
    }

    #[test]
    fn test_names_are_toml_escaped() {
        let json = r#"{
            "monitorList": [
                {"name": "He said \"hi\"", "type": "http", "url": "https://example.com"}
            ]
        }"#;

        let toml = convert_kuma_to_hora(json).unwrap();
        let parsed: toml::Table = toml::from_str(&toml).expect("valid TOML");
        assert_eq!(
            parsed["monitors"][0]["name"].as_str(),
            Some("He said \"hi\"")
        );
    }

    #[test]
    fn control_characters_and_duplicate_names_still_load() {
        // A name with control characters, a duplicated name, and an unsupported
        // monitor whose name tries to break out of its comment.
        let json = r#"{
            "monitorList": [
                {"name": "Bell\u0007 and\ttab\u001b[0m", "type": "http", "url": "https://a.example"},
                {"name": "Web", "type": "http", "url": "https://b.example"},
                {"name": "Web", "type": "http", "url": "https://c.example"},
                {"name": "x\n[[monitors]]\nid = \"evil\"", "type": "docker"}
            ]
        }"#;

        let toml = convert_kuma_to_hora(json).unwrap();
        let config = crate::config::parse_with_exec_dir(&format!("[page]\n[server]\n{toml}"), None)
            .expect("generated config loads");
        let ids: Vec<&str> = config.monitors.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["bell-and-tab-0m", "web", "web-2"]);
        assert_eq!(config.monitors[0].name, "Bell\u{7} and\ttab\u{1b}[0m");
    }

    #[test]
    fn dns_resolvers_are_bracketed_or_commented() {
        let json = r#"{
            "monitorList": [
                {"name": "v6", "type": "dns", "hostname": "example.com",
                 "dns_resolve_server": "2606:4700:4700::1111"},
                {"name": "named", "type": "dns", "hostname": "example.com",
                 "dns_resolve_server": "dns.google"},
                {"name": "list", "type": "dns", "hostname": "example.com",
                 "dns_resolve_server": "9.9.9.9, 1.1.1.1"}
            ]
        }"#;

        let toml = convert_kuma_to_hora(json).unwrap();
        assert!(
            toml.contains(r#"dns_resolver = "[2606:4700:4700::1111]:53""#),
            "{toml}"
        );
        assert!(
            toml.contains("# dns_resolver \"dns.google:53\" not supported"),
            "{toml}"
        );
        assert!(toml.contains(r#"dns_resolver = "9.9.9.9:53""#), "{toml}");
        crate::config::parse_with_exec_dir(&format!("[page]\n[server]\n{toml}"), None)
            .expect("generated config loads");
    }

    fn converted(monitors: &str) -> (String, crate::config::Config) {
        let toml = convert_kuma_to_hora(&format!("{{\"monitorList\": [{monitors}]}}"))
            .expect("a readable backup");
        let config = crate::config::parse(&format!("[page]\n[server]\n{toml}"))
            .unwrap_or_else(|err| panic!("does not load: {err:#}\n{toml}"));
        (toml, config)
    }

    /// Kuma's defaults are not worth a comment each.
    #[test]
    fn a_plain_monitor_comes_out_plain() {
        let (toml, _) = converted(
            r#"{"name": "Site", "type": "http", "url": "https://example.com", "active": 1,
                "upsideDown": false, "maxredirects": 10, "resendInterval": 0, "maxretries": 0,
                "method": "GET", "body": null, "authMethod": "", "proxyId": null, "headers": null,
                "keyword": null, "jsonPath": "$", "description": null, "packetSize": 56}"#,
        );
        let block = toml.split_once("[[monitors]]").unwrap().1;
        assert!(!block.contains('#'), "{toml}");
    }

    /// One monitor's odd values cost that value at most, never the import.
    #[test]
    fn odd_values_do_not_fail_the_import() {
        let (toml, config) = converted(
            r#"{"name": "Decimal", "type": "http", "url": "https://a.example", "interval": 60,
                "timeout": 47.2},
               {"name": "Text", "type": "http", "url": "https://b.example", "interval": "90",
                "timeout": {}, "keyword": 12},
               {"name": 7, "type": "ping", "hostname": "c.example"},
               "not a monitor""#,
        );
        assert_eq!(config.monitors.len(), 3, "{toml}");
        assert_eq!(config.monitors[0].timeout_secs, 48);
        assert_eq!(config.monitors[1].interval_secs, 90);
    }

    /// What would do something else than in Kuma, or not load, is there to be
    /// uncommented.
    #[test]
    fn paused_inverted_and_refused_monitors_are_commented_out() {
        let (toml, config) = converted(
            r#"{"id": 1, "name": "Old", "type": "group", "active": false},
               {"id": 2, "name": "Inner", "type": "group", "parent": 1},
               {"name": "Paused", "type": "http", "url": "https://a.example", "active": 0},
               {"name": "In a paused group", "type": "http", "url": "https://b.example",
                "parent": 2},
               {"name": "Closed port", "type": "port", "hostname": "c.example", "port": 23,
                "upsideDown": true},
               {"name": "CAA", "type": "dns", "hostname": "d.example", "dns_resolve_type": "CAA"},
               {"name": "No\nhost", "type": "ping"},
               {"name": "Kept", "type": "http", "url": "https://e.example"}"#,
        );
        assert_eq!(config.monitors.len(), 1, "{toml}");
        assert_eq!(config.monitors[0].id, "kept");
        for said in [
            "# Commented out \"Paused\": paused in Uptime Kuma",
            "# target = \"https://a.example\"",
            "# Commented out \"In a paused group\": paused in Uptime Kuma",
            "# Commented out \"Closed port\": it was in upside down mode",
            "# target = \"c.example:23\"",
            "# Commented out \"CAA\": Hora refuses it as it is",
            "# Commented out \"No\\nhost\": Hora refuses it as it is",
        ] {
            assert!(toml.contains(said), "{said}\n{toml}");
        }
    }

    #[test]
    fn only_the_assertion_of_its_type_is_kept() {
        let (toml, config) = converted(
            r#"{"name": "Was a keyword", "type": "http", "url": "https://a.example",
                "keyword": "ok", "jsonPath": "status", "expectedValue": "up", "method": "HEAD"}"#,
        );
        assert!(toml.contains("# keyword \"ok\" not kept"), "{toml}");
        assert!(toml.contains("# jsonPath \"status\" not kept"), "{toml}");
        let crate::config::MonitorKind::Http(spec) = &config.monitors[0].spec else {
            panic!("an http monitor");
        };
        assert!(!spec.asserts_body());
        // Nothing left that needs a body.
        assert!(toml.contains("method = \"HEAD\""), "{toml}");
    }

    #[test]
    fn plain_jsonata_paths_become_jsonpaths() {
        for (jsonata, jsonpath) in [
            ("$.status", Some("$.status")),
            ("$", Some("$")),
            ("status", Some("$.status")),
            ("data.items[0].state", Some("$.data.items[0].state")),
            ("items[-1]", Some("$.items[-1]")),
            ("head.`content-type`", Some("$[\"head\"][\"content-type\"]")),
            ("$count(items)", None),
            ("a = 1", None),
            ("a - b", None),
            ("items[price > 3].name", None),
            ("a or b", None),
            ("a..b", None),
            ("a.", None),
            ("'text'", None),
            ("", None),
        ] {
            assert_eq!(json_query(jsonata).as_deref(), jsonpath, "{jsonata}");
        }
        let (toml, _) = converted(
            r#"{"name": "Count", "type": "json-query", "url": "https://a.example",
                "jsonPath": "$count(items)", "expectedValue": "3"},
               {"name": "More", "type": "json-query", "url": "https://b.example",
                "jsonPath": "load", "jsonPathOperator": ">", "expectedValue": 3}"#,
        );
        assert!(toml.contains("# jsonPath \"$count(items)\" not converted"));
        assert!(toml.contains("json_query = \"$.load\""), "{toml}");
        assert!(toml.contains("# jsonPathOperator \">\" \"3\" not converted"));
        assert!(!toml.contains("json_expected"), "{toml}");
    }

    #[test]
    fn a_header_that_is_not_a_text_does_not_cost_the_others() {
        let (toml, _) = converted(
            r#"{"name": "A", "type": "http", "url": "https://a.example",
                "headers": "{\"X-Key\": \"k\", \"X-Version\": 2, \"X-List\": [1]}"},
               {"name": "B", "type": "http", "url": "https://b.example", "headers": "X-Key: k"}"#,
        );
        assert!(
            toml.contains(r#"headers = { "X-Key" = "k", "X-Version" = "2" }"#),
            "{toml}"
        );
        assert!(toml.contains("# header \"X-List\" not kept"), "{toml}");
        assert!(toml.contains("# headers not kept: not a JSON object"));
    }

    #[test]
    fn settings_without_a_counterpart_are_said() {
        let (toml, _) = converted(
            r#"{"name": "A", "type": "http", "url": "https://a.example", "maxredirects": 0,
                "resendInterval": 5, "authMethod": "basic", "basic_auth_pass": "hunter2",
                "proxyId": 3, "body": "{}", "description": "a\n[[monitors]]"}"#,
        );
        for said in [
            "# maxredirects 0 not supported",
            "# resendInterval was 5",
            "# authMethod \"basic\" not kept",
            "# proxyId not kept",
            "# body not kept",
            "# \"a\\n[[monitors]]\"",
        ] {
            assert!(toml.contains(said), "{said}\n{toml}");
        }
        assert!(!toml.contains("hunter2"));
    }
}
