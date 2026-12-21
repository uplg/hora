//! Producer writes: push heartbeats and pushed alerts.

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;

use hora_core::config::{Kind, Monitor, MonitorKind};
use hora_core::db::{self};
use hora_core::notifications::{AlertSeverity, Event};
use hora_core::status::CheckStatus;

use crate::auth::{Viewer, ct_eq, push_token_is};
use crate::error::AppError;
use crate::flood;
use crate::{AppState, MAX_ALERT_DEDUP_CHARS, MAX_ALERT_TAG_CHARS, MAX_ALERT_TAGS};
use hora_core::{MAX_ALERT_TITLE_CHARS, MAX_PUSH_MSG_CHARS};

#[derive(Debug, Deserialize)]
pub(crate) struct PushQuery {
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    msg: Option<String>,
    /// Read as text: a Kuma producer sends fractional milliseconds, or an
    /// empty value (see [`parse_ping`]).
    #[serde(default)]
    ping: Option<String>,
}

/// The largest latency a heartbeat may report, in milliseconds: a day.
const MAX_PING_MS: i64 = 86_400_000;

#[utoipa::path(
    post,
    path = "/api/push/{id}",
    description = "A push monitor with `kuma_push = true` is also reached the way Uptime Kuma's producers call it: `GET` or `POST /api/push/<push_token>`, the token in place of the id and no header. The answer is then `{\"ok\":true}`, a fractional `ping` is rounded and an empty one ignored, and a body is never read.",
    params(
        ("id" = String, Path, description = "Push monitor id"),
        ("status" = Option<String>, Query, description = "up (default), down or degraded"),
        ("msg" = Option<String>, Query, description = "Optional detail recorded with the heartbeat"),
        ("ping" = Option<i64>, Query, description = "Optional round-trip latency in ms (>= 0)")
    ),
    request_body(content = Option<hora_core::mesh::wire::HeartbeatBody>, description = "Only between two Hora, and optional: the maintenance windows the sending peer plans. Applied only for a peer with `accept_maintenance_secs` whose heartbeat carries its `listen_token`; ignored for a push monitor. A heartbeat without a body announces none"),
    security((), ("push_token" = [])),
    responses(
        (status = 200, description = "Heartbeat recorded (`ok`, or `{\"ok\":true}` on a Kuma push URL)"),
        (status = 400, description = "Unknown status, or a ping that is negative or over a day"),
        (status = 401, description = "Missing or wrong X-Push-Token (also for an unknown id, so ids cannot be probed), or a `?token=` in the URL: a write takes its token from a header only")
    )
)]
pub(crate) async fn push(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<PushQuery>,
    method: axum::http::Method,
    headers: HeaderMap,
    // Taken unread: nothing of it is buffered for a caller that has not
    // shown its token, and a job's heartbeat body is never read at all. Only
    // an authorized peer's is, bounded, for the maintenance it announces.
    body: axum::body::Body,
) -> Result<Response, AppError> {
    // axum routes HEAD to the GET handler. HEAD is safe by definition: a link
    // preview or a checker sending one must never record a heartbeat, whatever
    // the path holds.
    if method == axum::http::Method::HEAD {
        return Ok((
            StatusCode::METHOD_NOT_ALLOWED,
            [(axum::http::header::ALLOW, "GET, POST")],
        )
            .into_response());
    }
    let config = state.config.borrow().clone();
    // A Kuma push URL carries the monitor's token where the id goes: the
    // path itself authorizes, for the monitors that opted in (validation
    // keeps their tokens apart from every id). Anything else reached by GET
    // is refused like a wrong token.
    if let Some(monitor) = kuma_monitor(&config, &id) {
        let status = parse_status(query.status.as_deref())?;
        let ping = parse_ping(query.ping.as_deref(), true)?;
        let msg = bounded_msg(query.msg.as_deref());
        db::insert_push(&state.core, &monitor.id, status, ping, msg.as_deref()).await?;
        return Ok(Json(serde_json::json!({ "ok": true })).into_response());
    }
    if method == axum::http::Method::GET {
        return Err(AppError::Unauthorized("invalid push token"));
    }
    // A push id is either a push monitor or a watched peer's listen id (peers
    // heartbeat the same endpoint); the expected token comes from whichever
    // matches, with its explicit opt-out.
    let (expected_token, open, peer) = if let Some(monitor) = config
        .monitors
        .iter()
        .find(|monitor| monitor.id == id && monitor.kind() == Kind::Push)
    {
        (
            monitor.push_token.as_ref(),
            monitor.allow_unauthenticated,
            None,
        )
    } else if let Some(peer) = config
        .peers
        .iter()
        .find(|peer| peer.is_watched() && peer.listen_id() == id)
    {
        (
            peer.listen_token.as_ref(),
            peer.allow_unauthenticated,
            Some(peer),
        )
    } else {
        // The same 401 as a wrong token: a 404 here would tell anyone which
        // push ids exist (and so which ones to try tokens on). The operator
        // finds a typo'd id in the log - unless it may be a mistyped Kuma
        // token, which stays out of it.
        if config.monitors.iter().any(is_kuma_push) {
            tracing::debug!("push for an unknown id or Kuma token");
        } else {
            tracing::debug!(id = %hora_core::bounded(&id, 64), "push for an unknown id");
        }
        return Err(AppError::Unauthorized("invalid push token"));
    };

    // The id is public, so it never authorizes on its own: the token must
    // match, in the `X-Push-Token` header (kept out of access logs). Only the
    // explicit `allow_unauthenticated` opens the id - config validation
    // refuses a push id with neither, and this holds even if it did not.
    let authorized = match expected_token {
        Some(expected) => push_token_is(&headers, expected),
        None => open,
    };
    if !authorized {
        return Err(AppError::Unauthorized("invalid push token"));
    }

    let status = parse_status(query.status.as_deref())?;
    let ping = parse_ping(query.ping.as_deref(), false)?;
    let msg = bounded_msg(query.msg.as_deref());
    db::insert_push(&state.core, &id, status, ping, msg.as_deref()).await?;
    // The heartbeat is recorded whatever its announcement is worth: a peer
    // that is alive must never read as silent because of what it announced.
    if let Some(peer) = peer {
        apply_announcement(&state, peer, expected_token.is_some(), body).await;
    }
    Ok("ok".into_response())
}

fn is_kuma_push(monitor: &Monitor) -> bool {
    matches!(&monitor.spec, MonitorKind::Push(push) if push.kuma_push)
}

/// The `kuma_push` monitor whose token is `segment`. Every such token is
/// compared, in constant time, so the answer's timing tells nothing about
/// which one came close.
fn kuma_monitor<'a>(config: &'a hora_core::config::Config, segment: &str) -> Option<&'a Monitor> {
    config
        .monitors
        .iter()
        .filter(|monitor| is_kuma_push(monitor))
        .fold(None, |found, monitor| {
            let matches = monitor
                .push_token
                .as_ref()
                .is_some_and(|token| ct_eq(segment, token.as_ref()));
            found.or(matches.then_some(monitor))
        })
}

/// A typo'd status must fail loudly: recording `status=dwon` as "up" would
/// report the opposite of what the job meant.
fn parse_status(status: Option<&str>) -> Result<CheckStatus, AppError> {
    match status {
        None | Some("") => Ok(CheckStatus::Up),
        Some(word) => CheckStatus::parse(word)
            .ok_or(AppError::BadRequest("status must be up, down or degraded")),
    }
}

/// The reported latency in whole milliseconds. A latency a job reports is
/// at most a day: beyond it the figure is a bug in the job, and stored as it
/// is a handful of them would weigh on every average they enter. A Kuma
/// producer (`kuma`) may send a fraction (rounded) or an empty value (none).
fn parse_ping(ping: Option<&str>, kuma: bool) -> Result<Option<i64>, AppError> {
    let out_of_range = || AppError::BadRequest("ping must be between 0 and 86400000 ms (a day)");
    let Some(ping) = ping else {
        return Ok(None);
    };
    let ms = if kuma {
        if ping.is_empty() {
            return Ok(None);
        }
        let ms: f64 = ping.parse().map_err(|_| out_of_range())?;
        // In range (and finite) first, so the rounding below is exact.
        #[allow(clippy::cast_precision_loss)]
        if !(0.0..=MAX_PING_MS as f64).contains(&ms) {
            return Err(out_of_range());
        }
        format!("{ms:.0}").parse().map_err(|_| out_of_range())?
    } else {
        ping.parse().map_err(|_| out_of_range())?
    };
    if (0..=MAX_PING_MS).contains(&ms) {
        Ok(Some(ms))
    } else {
        Err(out_of_range())
    }
}

/// Bound the stored message so a buggy or hostile pusher can't bloat the DB.
fn bounded_msg(msg: Option<&str>) -> Option<String> {
    msg.map(|msg| {
        hora_core::fmt::printable(msg)
            .chars()
            .take(MAX_PUSH_MSG_CHARS)
            .collect::<String>()
    })
}

use hora_core::planned::MAX_ANNOUNCEMENT_BYTES;

/// Apply the maintenance windows a peer's heartbeat announces (see
/// `hora_core::planned::apply_announcement`, which decides what is accepted
/// and logs it). No body means "none planned": a window announced earlier is
/// withdrawn. A body that cannot be read - malformed, cut short, or larger
/// than [`MAX_ANNOUNCEMENT_BYTES`] - changes nothing.
async fn apply_announcement(
    state: &AppState,
    peer: &hora_core::config::Peer,
    authenticated: bool,
    body: axum::body::Body,
) {
    let now = jiff::Timestamp::now().as_second();
    let Ok(body) = axum::body::to_bytes(body, MAX_ANNOUNCEMENT_BYTES).await else {
        hora_core::planned::refuse_unreadable(peer, now);
        return;
    };
    let announced = if body.is_empty() {
        hora_core::mesh::wire::HeartbeatBody::default()
    } else if let Ok(announced) = serde_json::from_slice(&body) {
        announced
    } else {
        hora_core::planned::refuse_unreadable(peer, now);
        return;
    };
    if let Err(err) = hora_core::planned::apply_announcement(
        &state.core,
        peer,
        authenticated,
        &announced.maintenance,
        now,
    )
    .await
    {
        tracing::error!(peer = %peer.id, "failed to apply the peer's maintenance announcement: {err:#}");
    }
}

/// The JSON body of `POST /api/monitors/{id}/alert`. Every field is optional at
/// the deserialization layer so a missing one yields a clean 400 from the
/// handler rather than a 422 from the extractor.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub(crate) struct AlertRequest {
    /// `info` (default) | `warning` | `error` | `critical`.
    #[serde(default)]
    severity: Option<String>,
    /// Short headline (required, bounded).
    #[serde(default)]
    title: Option<String>,
    /// Free-form detail (optional, bounded).
    #[serde(default)]
    message: Option<String>,
    /// Coalescing key for the server-side anti-flood window (optional).
    #[serde(default)]
    dedup_key: Option<String>,
    /// Arbitrary key/value pairs folded into the message (optional).
    #[serde(default)]
    tags: std::collections::HashMap<String, String>,
}

#[derive(serde::Serialize, utoipa::ToSchema)]
pub(crate) struct AlertResponse {
    /// `dispatched` (sent to the channels and recorded) or `coalesced` (a
    /// `dedup_key` repeat dropped inside the anti-flood window).
    status: &'static str,
    /// The accepted severity.
    severity: &'static str,
    /// The recorded alert's id - only when `dispatched`.
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<i64>,
    /// The dedup key - echoed only when `coalesced`.
    #[serde(skip_serializing_if = "Option::is_none")]
    dedup_key: Option<String>,
    /// Repeats coalesced in this window so far - only when `coalesced`.
    #[serde(skip_serializing_if = "Option::is_none")]
    suppressed: Option<u64>,
    /// Seconds until the window reopens - only when `coalesced`.
    #[serde(skip_serializing_if = "Option::is_none")]
    retry_after_secs: Option<i64>,
}

#[utoipa::path(
    post,
    path = "/api/monitors/{id}/alert",
    params(
        ("id" = String, Path, description = "Monitor id the alert is attached to")
    ),
    request_body = AlertRequest,
    security(("push_token" = []), ("bearer" = [])),
    responses(
        (status = 202, description = "Alert dispatched to the monitor's channels (or coalesced)", body = AlertResponse),
        (status = 400, description = "Empty title or unknown severity"),
        (status = 401, description = "Missing/wrong X-Push-Token and no matching server.auth_token (also for an unknown monitor; the read-only server.view_token never authorizes), or a `?token=` in the URL"),
        (status = 404, description = "Unknown monitor (operator token only)")
    )
)]
pub(crate) async fn post_alert(
    State(state): State<AppState>,
    Path(id): Path<String>,
    viewer: Viewer,
    headers: HeaderMap,
    Json(request): Json<AlertRequest>,
) -> Result<(StatusCode, Json<AlertResponse>), AppError> {
    let config = &viewer.config;
    let monitor = config.find_monitor(&id);

    // Authenticate with the monitor's own push_token (preferred, via the
    // X-Push-Token header kept out of access logs) or the operator token
    // (never the read-only one).
    // Dispatching to channels can flood, so - unlike a read-only view - the
    // endpoint stays closed unless a credential is configured and matches.
    // Without the operator token an unknown id answers the same 401 as a
    // known one, so the endpoint cannot be used to probe private monitor ids.
    let item_token_ok = monitor
        .and_then(|monitor| monitor.push_token.as_ref())
        .is_some_and(|expected| push_token_is(&headers, expected));
    if !item_token_ok && !viewer.is_operator() {
        return Err(AppError::Unauthorized(
            "alerting requires the monitor's push_token (X-Push-Token) or server.auth_token",
        ));
    }
    let monitor = monitor.ok_or(AppError::NotFound("unknown monitor"))?;

    // Validate the body.
    let severity = match request.severity.as_deref() {
        None | Some("") => AlertSeverity::Info,
        Some(value) => AlertSeverity::parse(value).ok_or(AppError::BadRequest(
            "severity must be info, warning, error or critical",
        ))?,
    };
    let title = hora_core::bounded(
        request.title.as_deref().unwrap_or(""),
        MAX_ALERT_TITLE_CHARS,
    );
    if title.is_empty() {
        return Err(AppError::BadRequest("title must not be empty"));
    }
    let dedup_key: Option<String> = request
        .dedup_key
        .as_deref()
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .map(|key| key.chars().take(MAX_ALERT_DEDUP_CHARS).collect());
    // The producer's text, with any tags folded in ("just enrich the message"),
    // bounded so a buggy producer can't bloat the row.
    let message = render_alert_message(request.message.as_deref().unwrap_or(""), &request.tags);

    // Anti-flood: a dedup_key that recurs inside the window is coalesced here,
    // so the rate-limiting lives in Hora and every producer benefits.
    let window = i64::try_from(config.alerts.push_alert_window_secs).unwrap_or(i64::MAX);
    let now = jiff::Timestamp::now().as_second();
    if let flood::Admission::Coalesce {
        suppressed,
        retry_after,
    } = state.flood.admit(&id, dedup_key.as_deref(), now, window)
    {
        tracing::info!(monitor = %id, suppressed, "pushed alert coalesced");
        return Ok((
            StatusCode::ACCEPTED,
            Json(AlertResponse {
                status: "coalesced",
                severity: severity.as_str(),
                id: None,
                dedup_key,
                suppressed: Some(suppressed),
                retry_after_secs: Some(retry_after),
            }),
        ));
    }

    // Record the timeline line first (so the 202 reflects a durable row), then
    // fan the alert out to the monitor's channels. The dispatch is spawned, so a
    // slow channel never holds up the producer.
    let alert_id = db::insert_pushed_alert(
        &state.core,
        &id,
        severity.as_str(),
        &title,
        &message,
        dedup_key.as_deref(),
    )
    .await
    // Nothing was recorded or sent: reopen the anti-flood window, or the
    // producer's retry would be answered "coalesced" for an alert that
    // never existed.
    .inspect_err(|_| state.flood.release(&id, dedup_key.as_deref()))?;
    spawn_alert_dispatch(&state, monitor, severity, title.clone(), message);

    tracing::info!(monitor = %id, severity = severity.as_str(), %title, "pushed alert dispatched");
    Ok((
        StatusCode::ACCEPTED,
        Json(AlertResponse {
            status: "dispatched",
            severity: severity.as_str(),
            id: Some(alert_id),
            dedup_key,
            suppressed: None,
            retry_after_secs: None,
        }),
    ))
}

/// Fan a pushed alert out to a monitor's channels in the background, so a slow
/// channel never blocks the 202. The owned strings outlive the request.
fn spawn_alert_dispatch(
    state: &AppState,
    monitor: &Monitor,
    severity: AlertSeverity,
    title: String,
    message: String,
) {
    let notifier = state.notifier.clone();
    let name = monitor.name.clone();
    let notify = monitor.notify.clone();
    tokio::spawn(async move {
        notifier
            .load_full()
            .dispatch(
                Event::Alert {
                    monitor: &name,
                    severity,
                    title: &title,
                    message: &message,
                },
                notify.as_deref(),
            )
            .await;
    });
}

/// Build the stored/sent alert message: the producer's text, then each tag as a
/// `key=value` line (sorted, so the same alert always reads identically). Every
/// part is trimmed and bounded.
fn render_alert_message(message: &str, tags: &std::collections::HashMap<String, String>) -> String {
    let mut out = hora_core::bounded(message, MAX_PUSH_MSG_CHARS);
    let mut pairs: Vec<(&String, &String)> = tags.iter().collect();
    pairs.sort_by(|a, b| a.0.cmp(b.0));
    for (key, value) in pairs.into_iter().take(MAX_ALERT_TAGS) {
        let key = hora_core::bounded(key, MAX_ALERT_TAG_CHARS);
        if key.is_empty() {
            continue;
        }
        let value = hora_core::bounded(value, MAX_ALERT_TAG_CHARS);
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&key);
        out.push('=');
        out.push_str(&value);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::HashMap;

    #[test]
    fn alert_message_folds_tags_in_sorted_order() {
        let tags = HashMap::from([
            ("task_id".to_owned(), "t1".to_owned()),
            ("patch_id".to_owned(), "9f3c".to_owned()),
        ]);
        // Producer text first, then each tag as `key=value`, keys sorted so the
        // same alert always reads identically.
        assert_eq!(
            render_alert_message("3/12 ops failed", &tags),
            "3/12 ops failed\npatch_id=9f3c\ntask_id=t1"
        );
    }

    #[test]
    fn alert_message_handles_empty_text_and_tags() {
        assert_eq!(render_alert_message("  boom  ", &HashMap::new()), "boom");
        // No producer text: the message is just the tag lines.
        let tags = HashMap::from([("k".to_owned(), "v".to_owned())]);
        assert_eq!(render_alert_message("", &tags), "k=v");
        // Nothing at all yields an empty message.
        assert_eq!(render_alert_message("", &HashMap::new()), "");
    }
}
