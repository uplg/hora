---
title: Configuration
description: The config file, environment interpolation, live reload, and validation.
---

Everything lives in one TOML file, read from `$HORA_CONFIG` (default
`./config.toml`). The annotated
[`config.example.toml`](https://github.com/uplg/hora/blob/main/config.example.toml)
documents every option; this page covers the mechanics.

## Sections

| Section | What it holds |
| --- | --- |
| `[page]` | Status page title, days rendered in the uptime bars |
| `[server]` | Bind address, database path, CORS, rate limits, the operator token (`auth_token`), the read-only token (`view_token`), group tokens |
| `[[channels]]` | Named notification channels (Telegram, Discord, email, ...) |
| `[alerts]` | Fail threshold, cert expiry warning, retention, alert grouping, still-down reminders, channel watchdog, where local-only downs go (`notify_unconfirmed`) |
| `[[brokers]]` | MQTT brokers, one shared connection each, read by [MQTT monitors](../guides/monitors/#mqtt) |
| `[[maintenance]]` | Scheduled windows that mute alerts |
| `[[incidents]]` | Manual announcements shown as a status page banner |
| `[[monitors]]` | The monitors themselves |
| `[connectivity]` | Telling this machine being offline from everything being down ([Concepts](../concepts/#when-horas-own-machine-is-offline)) |
| `[digest]` | The periodic recap sent to your channels (optional) |
| `[updates]` | The daily check for a new Hora release, and who is told ([Upgrading](../upgrading/#knowing-a-new-release-is-out)) |
| `[health]` / `[[peers]]` | Mutual surveillance ([dead-man's switch](../guides/peers/)) |
| `[config_monitor]` / `[self_monitor]` | Name, group and routes of the built-in [configuration](#a-faulty-entry-does-not-stop-the-daemon) and [self-check](../guides/peers/#the-self-check-monitor) monitors (optional) |

## Secrets stay in the environment

Any `${VAR}` in the file is replaced with the environment variable at load:

```toml
[[channels]]
name = "ops"
type = "telegram"
token = "${HORA_TELEGRAM_TOKEN}"
chat_id = "123456"
```

A variable that is not set expands to nothing and is **warned about**, with
the key that uses it (`channels[0].token: environment variable
HORA_TELEGRAM_TOKEN is not set ...`): the load does not fail, since the
config can be fixed and reloaded while Hora runs.

| Written | Means |
| --- | --- |
| `${VAR}` | the variable's value; nothing, with a warning, when it is not set |
| `${VAR:-fallback}` | the value, or `fallback` when the variable is unset or empty |
| `${VAR:-}` | the value, or nothing, without a warning: the way to say a value is optional |
| `$${` | a literal `${` (in a keyword or a body assertion) |

The fallback is plain text up to the first `}`: it is not expanded itself and
cannot contain `{` or `}`. Only string values are expanded, never keys or
comments. A `${...}` that is not a variable name, or whose fallback holds a
`{`, is left as written, with a warning; so is warned about a variable whose
value is not valid Unicode (it expands to nothing).

A channel whose token or URL is empty **is disabled** rather than
half-configured - the others keep working - and the load says so (`channel
ops: token is empty, the channel is disabled until it is set`);
[`hora doctor`](../reference/cli/#hora-doctor) lists it as disabled.
[`hora check`](../reference/cli/#hora-check) prints and counts all of these
warnings, and `hora check --strict` exits non-zero on them. An empty *access
token* (`auth_token`, `view_token`, a group token, `push_token`,
`listen_token`, `ping_token`) fails startup loudly instead of silently
meaning "no token required".

## Access tokens

| Key | What it opens |
| --- | --- |
| `server.auth_token` | The operator: private monitors, the operator's streams, and every write endpoint (silence, maintenance, announce, event, alert). |
| `server.view_token` | Read-only: every monitor, private ones and their failure detail included, on the read-only views. No write, no event markers, no silences, no channel health, no `/watchers`. |
| `[server.group_tokens]` | One group's full view on `/status/{group}` and its report. See [multi-tenant pages](../guides/multi-tenant/). |
| A monitor's `push_token` | Heartbeats and pushed alerts for that monitor. |
| A peer's `listen_token` | That peer's heartbeats and probe requests. |

```toml
[server]
auth_token = "${HORA_AUTH_TOKEN}"   # keep it for scripts and yourself
view_token = "${HORA_VIEW_TOKEN}"   # the one for a wall display's ?token= URL
```

Put `view_token`, not `auth_token`, in any URL that leaves your hands: a
kiosk, a bookmark, a colleague. If it leaks it shows the page; it cannot
mute an alert or pin a banner. The two must differ.

Four rules hold for all of them, checked at load:

- **At least 16 characters.** A shorter `auth_token`, `view_token`, group
  token, `push_token` or `listen_token` fails startup
  (`openssl rand -hex 16` makes one). A `ping_token` is the receiver's
  secret, so a short one only warns.
- **One token, one role.** The same value cannot be the operator's and a
  group's, or a push monitor's and a peer's: whoever holds one would hold the
  other. `hora check` refuses it.
- **A push monitor sets a `push_token`, a watched peer a `listen_token`.**
  Their ids are public (the page, the API, `/healthz`), so the id alone
  must not be enough to fake a heartbeat and hide an outage. On a network
  where everyone who can reach `/api/push` is trusted, the explicit opt-out
  is `allow_unauthenticated = true` on that monitor or peer; Hora then
  warns at each load.
- **Write endpoints take the token in a header only.** `?token=` works on
  the read-only views; on a write it is refused. See
  [Authentication](../reference/api/#authentication).

## Live reload - no blind window

To add, remove or change a monitor **without downtime**, just edit the config.
Hora applies the change by itself, about a second after the file stops
changing, and three things tell it to look:

- **File notifications.** Hora watches the config's *directory* and reacts to
  whatever happens to the file's name there, so every way of saving works:
  written in place, or written to a temporary file and renamed over the old
  one (Ansible's `template` module, most editors, `sed -i`). A symlinked
  config is followed through its links, which covers a Kubernetes
  `ConfigMap` (updated by swapping the `..data` link). Other files in the
  directory - the database, when it sits next to the config - wake nothing.
- **A re-read every 60 s**, wherever the notifications cannot be trusted.
  This is what applies a change where there are none: a network filesystem
  (NFS, SMB, 9p, sshfs) edited from another machine, some FUSE and overlay
  setups. It costs one read of the file a minute; a text that has not
  changed is not parsed. On Linux, with the config on a local filesystem
  (ext4, xfs, btrfs, ZFS, tmpfs, Unraid's user shares, mergerfs, ...) and
  not mounted as a single file, the re-read is off, so an idle Hora does not
  wake up for it, and a link higher up the path (a `current` directory
  swapped from one release to the next) is followed like the config's own.
  It comes back on by itself for as long as a watch cannot
  be placed (a directory of the path does not exist yet, the watch limit is
  reached), and for good once the notification backend reports an error.
  `hora doctor` says which case applies. A write that goes around a FUSE
  share - on Unraid, to `/mnt/cache/...` instead of `/mnt/user/...` - is
  announced to no one; SIGHUP applies it.
- **SIGHUP**, to apply it now: `kill -HUP <pid>` - in Docker,
  `docker kill -s HUP hora`.

### Mount the directory, not the file

In a container, mount the directory that holds the config
(`./config:/etc/hora`), never the file alone
(`./config/config.toml:/etc/hora/config.toml`). A file mounted on its own is
pinned to the file that existed when the container started: the first time
a tool replaces it on the host by renaming - which is how Ansible, most
editors and `git checkout` write - the container keeps reading the old one,
and neither the re-read nor SIGHUP can reach the new one before a restart.
Only an edit made in place still arrives.

Hora says so instead of silently not reloading: on Linux the daemon logs one
warning at startup when the config is a single-file mount or sits on a
network filesystem, `hora check` prints the same line among its warnings,
and [`hora doctor`](../reference/cli/#hora-doctor) reports it as `reload`.

On reload, unchanged monitors keep running untouched; only new, removed or
changed ones are started or stopped, and the notification channels are
rebuilt - adding a Telegram token takes effect live too. Existing checks never
pause, so there is no window where nothing is watching.

A few `[server]` settings are read once at startup and need a restart:
`bind`, `allowed_origins`, the rate limit (`rate_limit_burst`,
`rate_limit_refill_secs`), `client_ip_header`, `trusted_proxies`,
`max_connections`, `max_connections_per_ip`, `database_path` and `database`.

A reverse proxy talks HTTP/1.1 to Hora, which is what nginx, Caddy, Traefik
and HAProxy do unless told otherwise; your visitors still get HTTP/2 or HTTP/3
from the proxy. Only a proxy explicitly set to clear-text HTTP/2 (`h2c`)
towards Hora needs changing: Hora closes such a connection.

### Connections and memory

Hora serves a bounded number of HTTP connections at once, so that visitors
can never take the file descriptors its checks need:

```toml
[server]
max_connections = 1024         # the default
max_connections_per_ip = 256   # the default: a quarter of the above
```

One client address holds a quarter of the connections at most, so that a
single machine cannot keep the heartbeats of your jobs and peers from
getting in; its further connections are closed. An IPv6 client is counted
by its /64. Loopback is never limited, and neither is anyone when
`client_ip_header` is set: every connection then comes from your proxy.
`max_connections_per_ip = 0` turns the limit off.

Unset, the limit is 1024, fewer when the memory limit is small (a quarter
of it at 128 KiB a connection: 128 connections in a 64 MiB container), and
in every case at most half of the open-files limit. The startup log line
says the number in force. Connections beyond it wait in the kernel's queue;
a connection that stalls (no request, a request that never ends, a client
that stops reading) is closed after 30 to 60 seconds, an idle keep-alive
one after three minutes.

If the host itself runs out of descriptors or memory, checks are skipped
rather than recorded as failures, and the node reports itself degraded on
`/healthz` until they run again.

### Time zone

```toml
[server]
timezone = "Europe/Berlin"
```

The hours a person reads are written in this zone: on the status page, the
monitor pages, the history and the timeline, in the messages, in the output
of the CLI (`hora incidents`, `hora postmortem`, `hora timeline`...) and at
the start of each log line. Each hour carries the zone's abbreviation
(`13:47 CET`), a log line its offset (`2026-12-28T13:47:44.621433+01:00`),
and daylight saving time is followed. The hour-by-hour heatmap is drawn on
that clock too: its days and its hours are the zone's.

The value is an IANA name, from the database built into the binary, so a
container needs nothing more. `timezone = "system"` follows the host
instead: the `TZ` variable when it is set, `/etc/localtime` otherwise, and
UTC on a host that has neither (a bare container). Unset: UTC, as before,
whatever the host's zone. Read on reload.

What Hora counts stays in UTC, whatever the zone: the days of the uptime
bar, the months of the reports and of the SLO, the time of day given to
`--until`. The `schedule` of a push monitor and of the digest is read in
UTC too, unless it names its own `timezone`. The JSON API, the feeds and `/metrics` carry instants
(unix seconds, RFC 3339), not hours to read. A recurring `[[maintenance]]`
window has its own `timezone`.

### Summary refresh

```toml
[server]
summary_idle_refresh_secs = 300
```

The status summary (pages, `/api/summary`, `/metrics`, the peers' poll) is
rebuilt every 5 s while someone reads it and every
`summary_idle_refresh_secs` (default 30, 5..3600) while nobody does. The
first request after a quiet stretch still waits up to 2 s for a fresh build
once the summary is older than 10 s, so a longer pause saves database
reads without serving an old page. Read on every rebuild.

### Database pools

```toml
[server]
database = { cache_kib = 2048, max_connections = 4 }
```

Hora opens two connection pools on its database: its own (checks,
heartbeats, alerts) and one for the status pages' reads, so a busy page
never delays an alert. Each connection keeps a page cache of `cache_kib`
(default 4000 KiB, 64..1048576). `max_connections` (1..64) is both pools
together - not to be confused with the HTTP connections of
`[server] max_connections`: a third, rounded up, for Hora's own, the rest
for the pages', at least one each. Unset, that is 3 + 6 connections: at
most 36 MiB of page cache. The example above is 2 + 2 connections at
2 MiB, at most 8 MiB, for a small container; the pages then queue their
parallel queries on two connections. What falls out of the cache is still
in the OS page cache. Read at startup.

As a guide, the image with 300 monitors and a year of history uses about
18 MiB at rest and 45 MiB at the worst of a connection flood: a 64 MiB
limit is comfortable. A small fleet (ten monitors) stays under 20 MiB.

A reload is validated like a start: a faulty entry is left out and reported
(see [below](#a-faulty-entry-does-not-stop-the-daemon)); a file that cannot be
loaded at all is refused, and Hora keeps running with the previous config.

## Validation

```sh
hora check
hora check --strict     # a warning fails the check too
```

validates the configuration and exits non-zero on error - made for CI and
pre-deploy hooks. What the loader only warns about is printed and counted
("config.toml is valid, 2 warnings."): a `${VAR}` that is not set and a
channel disabled by an empty secret are among them. Validation is strict: inverted maintenance windows, cyclic
`depends_on` graphs, private monitors without a viewer token, short or empty
tokens and malformed cron schedules are all rejected, not discovered at
3 a.m. `hora check` names every faulty entry, not just the first, and fails
while there is one.

### A faulty entry does not stop the daemon

The daemon loads on top of the same validation, leniently: each monitor,
channel and maintenance window is checked on its own, a faulty one is left
out with an `ERROR` line naming it and the reason, and everything else
starts - ten monitors with one typo start nine. What the removal leaves
dangling is fixed rather than failed:

| Problem | Result |
| --- | --- |
| Monitor invalid (type error, unknown key, bad value, duplicate id) | Not loaded; of duplicates the first one is |
| Channel invalid (or a duplicate name) | Not loaded; routes to it are removed (one issue per channel) |
| Maintenance window invalid | Not loaded |
| A `notify` route to a channel that is not loaded | The route is removed; a monitor left with none alerts through the channels that no monitor or peer names, or through every channel if there are none |
| `confirm_with_peers` with a peer whose `ping_url` is not https | That peer is not asked; the others are |
| A token used for two roles | A group's is ignored; a `push_token` or `listen_token` still works, until you change it |
| A retention of 0 days | The default is used |
| A `ping_url` that is not an http(s) URL | The peer is still watched, but not pinged |
| `depends_on` names a monitor that is not loaded, or forms a cycle | That dependency is ignored |
| `server.group_tokens` group without a loaded monitor | Token ignored |
| `[digest]` invalid, logo unreadable | Digest not sent, no logo shown |

A live reload follows the same rules: an entry edited into an invalid state
stops until it is fixed. An older version of an entry you changed is never
kept running.

The built-in monitor **`hora-config`** ("Hora configuration") is down while
anything was left out, with every issue in its message, and alerts like any
monitor at the first failure. It recovers with the first load without
issues. Hora alone feeds it: it takes no push, and no monitor (nor a peer's
`listen_id`) may use the id. It is private by default: the operator's view
shows it, a visitor's does not, and its alerts go out either way. The
optional `[config_monitor]` section names, groups, routes and shows it:

```toml
[config_monitor]
name = "Config valid"      # default: "Hora configuration"
group = "Watchdog"         # status-page group; default: none
notify = ["ops"]           # default: every channel
public = true              # default: false (the operator's view only)
repeat_alert_secs = 86400  # "still down" reminders; default: [alerts], 0 = none
```

Its `notify` is checked like a monitor's: a channel that is not configured
fails `hora check`, and in the daemon a route to a channel that is not
loaded is removed and reported. A section the monitor cannot be built from
is reported too, and the defaults are used.

What has no partial form:

- **The file cannot be read, is not valid TOML, or a global section
  (`[server]`, `[alerts]`, `[health]`, `[[peers]]`, ...) is invalid** - and
  `[monitors]`, `[channels]` or `[maintenance]` in single brackets, which
  would read as an empty list. At
  startup Hora does not exit (a container would restart it in a loop): it
  answers every request with `503` (the reason is in its log, not in the
  answer, which anyone can read), and reads the file again every 5 s until it
  loads. On a live reload the monitors and channels keep
  running as loaded before, and `hora-config` says the file cannot be loaded.
- **No channel or no monitor could be loaded**, of the ones configured, or
  every channel is disabled by an empty secret. Hora
  cannot alert anybody itself, so it withholds its external heartbeat
  (`[health] heartbeat_url`, and the peers') and the dead-man service raises
  the alarm.

### Bounds

Values that cannot work are refused too:

| Setting | Accepted |
| --- | --- |
| `interval_secs`, `timeout_secs`, `expect_every_secs`, `health.interval_secs` | at most 30 days (2592000) |
| `expected_status` | statuses from 100 to 599 and classes `"1xx"` to `"5xx"`; a list is not empty |
| `method` | `"GET"` or `"HEAD"`, on an http monitor; no `"HEAD"` with `keyword`, `json_query`, `jq` or `number_regex` |
| `jq_operator` | `==`, `!=`, `<`, `<=`, `>` or `>=`, with a `jq`; so is `jq_expected` |
| `fail_threshold` on a monitor | at least 1 |
| `retention_days`, `alerts.default_retention_days` | at least 1 |
| `connectivity.targets` | 1 to 16 `host:port` (an empty list only with `check = false`) |
| A `tcp` target's port | 1 to 65535 |
| `ping_url` | an `http://` or `https://` URL |
| `retry_interval_secs` on a monitor | from 1 to its `interval_secs`; not on a push monitor |
| A `[[maintenance]]` window | `start` and `end`, or a `cron` with `duration_secs` from 1 to a week (604800) and an IANA `timezone` |
| `repeat_alert_secs`, in `[alerts]`, on a monitor, in `[config_monitor]` or `[self_monitor]` | 0 (off) or at most 30 days (2592000) |
| An IPv6 `tcp` target | bracketed: `[::1]:80`, not `::1:80` |
| `dns_resolver` | an IP and a port (`8.8.8.8:53`, `[2620:fe::fe]:53`), not a hostname |
| A broker's `url` | `mqtt://host:port` or `mqtts://host:port`, no credentials, path or query in it |
| A broker's `keep_alive_secs` / `max_packet_kb` | 5 to 300 / 1 to 1024 |
| `topic` on an mqtt monitor | a concrete topic, no `+` or `#` wildcards |
| `max_age_secs` | at most 30 days, on an mqtt monitor |

A `timeout_secs` longer than `interval_secs` is accepted with a warning
(which `hora check` prints, and `hora check --strict` refuses); push and
mqtt monitors send no probe, so theirs is not checked.

Before upgrading, run `hora check` with the **new** binary against your
config: a key or a value an older release accepted may be refused now (see
[Upgrading](../upgrading/)).

## Retention and downsampling

Raw checks are kept per monitor (`retention_days`, default
`alerts.default_retention_days = 90`). Alongside them, every ended hour is
rolled up into an hourly bucket; hourly buckets become daily ones after 90
days, kept for a year. The daily
uptime bars keep working beyond the raw retention window, and the database
never grows forever. Raw checks are kept 26 hours at least, whatever the
retention, and the last heartbeat of a push monitor for as long as the monitor
exists. Closed incidents age out a year after their end; expired silences and
announcements after a year. Nothing is deleted while an entry of the config
is left out: it may be a typo. The prune runs every 6 hours (the first one 5 minutes after
start) and deletes five minutes of checks per statement, pausing in
between, so the checks being recorded never wait on it. A tick spends at
most two minutes deleting: after lowering a retention a lot, the backlog is
worked off over the following ticks, five minutes apart, with the hourly
roll-ups in between. The WAL file
(`<db>-wal`) is truncated back to 64 MiB after each checkpoint.

### Removed monitors

Taking a monitor out of the config does not delete its history at once.
Hora notes when the id disappeared, logs a warning that names it and the
date its data will go, and deletes its checks, aggregates and incidents
**7 days** later. Put the id back within the week (after a rename, or a
monitor commented out for an afternoon) and everything is kept. Watched
peers are treated the same way, by their `listen_id`.

For backups, `hora backup <dest>` snapshots the live database with SQLite's
`VACUUM INTO` - see the [CLI reference](../reference/cli/#hora-backup).
