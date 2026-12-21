//! Build the active notification channels from configuration.
//!
//! The set of channels is rebuilt on every config reload and swapped in
//! atomically, so changing credentials or adding a channel takes effect live,
//! without a restart. The per-channel failure counters (the notification
//! watchdog's state) are carried across rebuilds via a shared [`HealthMap`], so
//! a channel that has been failing for two days is not silently forgiven just
//! because the operator touched an unrelated setting.

use std::sync::Arc;

use arc_swap::ArcSwap;
use hora_notify::{
    DiscordNotifier, Dispatcher, EmailConfig, EmailNotifier, FreeMobileNotifier, GotifyNotifier,
    HealthMap, MatrixNotifier, Notifier, NtfyNotifier, PushoverNotifier, SlackNotifier,
    TelegramNotifier, WebhookNotifier,
};
use reqwest::Client;

use crate::config::{Channel, Config};

// Re-exported so the binary and web layer can emit one (`hora test-alert`, the
// alert endpoint) without their own hora-notify dependency.
pub use hora_notify::{AlertSeverity, ChannelHealthEntry, Event};

/// A hot-swappable set of notification channels shared across tasks.
pub type Notifiers = Arc<ArcSwap<Dispatcher>>;

/// Build the dispatcher for the current configuration. Channels whose secret is
/// empty (e.g. an unset `${VAR}`) are skipped rather than failing at send
/// time; the load warned about each by name. When `health` is `Some`, the existing per-channel failure counters are
/// reused — used on config reload so the watchdog's memory survives.
///
/// `client` should be [`http::notify_client`](crate::http::notify_client).
#[must_use]
pub fn build(config: &Config, client: &Client, health: Option<HealthMap>) -> Dispatcher {
    let channels = build_channels(config, client);
    let threshold = config.alerts.channel_fail_threshold;
    match health {
        Some(h) => Dispatcher::with_health(channels, threshold, h),
        None => Dispatcher::new(channels, threshold),
    }
}

/// Build the shared, hot-swappable notifier handle from the initial config.
#[must_use]
pub fn shared(config: &Config, client: &Client) -> Notifiers {
    Arc::new(ArcSwap::from_pointee(build(config, client, None)))
}

/// A health snapshot of all channels, for `top` and `/api/summary`.
#[must_use]
pub fn health_snapshot(notifiers: &Notifiers) -> Vec<ChannelHealthEntry> {
    notifiers.load().health_snapshot()
}

/// Instantiate the configured channels. Channels whose secret is empty (e.g. an
/// unset `${VAR}`) are skipped rather than failing at send time - the load
/// warned about each; a misconfigured email relay disables just that channel
/// (warned, not fatal).
fn build_channels(config: &Config, client: &Client) -> Vec<(String, Box<dyn Notifier>)> {
    config
        .channels
        .iter()
        .filter(|channel| channel.is_configured())
        .filter_map(|channel| {
            let notifier: Box<dyn Notifier> = match channel {
                Channel::Telegram { token, chat_id, .. } => Box::new(TelegramNotifier::new(
                    client.clone(),
                    token.as_ref().to_owned(),
                    chat_id.clone(),
                )),
                Channel::Discord { webhook_url, .. } => Box::new(DiscordNotifier::new(
                    client.clone(),
                    webhook_url.as_ref().to_owned(),
                )),
                Channel::Slack { webhook_url, .. } => Box::new(SlackNotifier::new(
                    client.clone(),
                    webhook_url.as_ref().to_owned(),
                )),
                Channel::Webhook { url, .. } => Box::new(WebhookNotifier::new(
                    client.clone(),
                    url.as_ref().to_owned(),
                )),
                Channel::Matrix {
                    homeserver,
                    token,
                    room_id,
                    ..
                } => Box::new(MatrixNotifier::new(
                    client.clone(),
                    homeserver.clone(),
                    token.as_ref().to_owned(),
                    room_id.clone(),
                )),
                Channel::FreeMobile { user, pass, .. } => Box::new(FreeMobileNotifier::new(
                    client.clone(),
                    user.clone(),
                    pass.as_ref().to_owned(),
                )),
                Channel::Email {
                    host,
                    port,
                    username,
                    password,
                    from,
                    to,
                    implicit_tls,
                    ..
                } => match EmailNotifier::new(EmailConfig {
                    host: host.clone(),
                    port: *port,
                    username: username.clone(),
                    password: password.as_ref().to_owned(),
                    from: from.clone(),
                    to: to.clone(),
                    implicit_tls: *implicit_tls,
                }) {
                    Ok(notifier) => Box::new(notifier),
                    Err(err) => {
                        // A misconfigured relay disables just this channel.
                        tracing::warn!("channel {}: {err:#}", channel.name());
                        return None;
                    }
                },
                Channel::Ntfy { url, token, .. } => Box::new(
                    NtfyNotifier::new(
                        client.clone(),
                        url.as_ref().to_owned(),
                        // `token = "${NTFY_TOKEN:-}"` is a public topic, not an
                        // empty bearer token.
                        token
                            .as_ref()
                            .filter(|token| !token.is_empty())
                            .map(|token| token.as_ref().to_owned()),
                    )
                    .with_sender(config.mesh_id()),
                ),
                Channel::Gotify { url, token, .. } => Box::new(GotifyNotifier::new(
                    client.clone(),
                    url.as_ref().to_owned(),
                    token.as_ref().to_owned(),
                )),
                Channel::Pushover { token, user, .. } => Box::new(
                    PushoverNotifier::new(
                        client.clone(),
                        token.as_ref().to_owned(),
                        user.as_ref().to_owned(),
                    )
                    .with_options(channel.pushover_options()),
                ),
            };
            Some((channel.name().to_owned(), notifier))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    /// A server answering every request with `reply`, `{addr}` in it standing
    /// for its own address. Returns its address and the requests' texts.
    async fn serve(reply: &'static str) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let requests = Arc::clone(&seen);
        let reply = reply.replace("{addr}", &addr);
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = vec![0; 8192];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]).into_owned();
                let moved = request.starts_with("POST /moved");
                requests.lock().unwrap().push(request);
                let ok = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let reply = if moved { ok } else { &reply };
                let _ = socket.write_all(reply.as_bytes()).await;
            }
        });
        (addr, seen)
    }

    const RECOVERED: Event<'static> = Event::Recovered {
        monitor: "API",
        local_only: false,
    };

    /// The sender's name in the title follows the config: only when another
    /// Hora node is known, and from the very next notification on a reload.
    #[tokio::test]
    async fn ntfy_titles_name_the_node_of_a_mesh_only() {
        let (addr, seen) =
            serve("HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
        let client = crate::http::notify_client().unwrap();
        let config = |peers: &str| {
            crate::config::parse(&format!(
                "[page]\n[server]\n[health]\nid = \"hora-a\"\n[[channels]]\nname = \"n\"\n\
                 type = \"ntfy\"\nurl = \"http://{addr}/topic\"\n{peers}"
            ))
            .unwrap()
        };
        let external = "[[peers]]\nid = \"hc\"\nname = \"HC\"\n\
                        ping_url = \"https://hc-ping.com/x\"\n";
        let hora = "[[peers]]\nid = \"hora-b\"\nname = \"B\"\n\
                    ping_url = \"https://b.example/api/push/hora-a\"\nping_token = \"tok\"\n";
        // One notifier set, swapped as a reload does.
        let notifiers = shared(&config(""), &client);
        for (peers, title) in [
            (String::new(), "API recovered"),
            (external.to_owned(), "API recovered"),
            (format!("{external}{hora}"), "[hora-a] API recovered"),
            (external.to_owned(), "API recovered"),
        ] {
            let health = notifiers.load().health();
            notifiers.store(Arc::new(build(&config(&peers), &client, Some(health))));
            let dispatcher = notifiers.load_full();
            assert_eq!(dispatcher.dispatch(RECOVERED, None).await.len(), 0);
            let request = seen.lock().unwrap().pop().unwrap();
            let sent = request
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(": ")?;
                    name.eq_ignore_ascii_case("title").then_some(value)
                })
                .expect("a title");
            assert_eq!(sent, title, "with peers: {peers}");
        }
    }

    /// A 301 turns the POST into a GET without a body: when that GET answered
    /// 200, a notification nobody got counted as delivered. A 308 repeats the
    /// request as it was, and is followed.
    #[tokio::test]
    async fn a_channel_follows_only_the_redirects_that_keep_its_request() {
        let client = crate::http::notify_client().unwrap();
        let send = |addr: String| {
            let toml = format!(
                "[page]\n[server]\n[[channels]]\nname = \"w\"\ntype = \"webhook\"\n\
                 url = \"http://{addr}/hook\"\n"
            );
            let dispatcher = build(&crate::config::parse(&toml).unwrap(), &client, None);
            async move { dispatcher.dispatch(RECOVERED, None).await.len() }
        };
        for reply in [
            "HTTP/1.1 301 Moved Permanently\r\nLocation: http://{addr}/moved\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            "HTTP/1.1 302 Found\r\nLocation: /moved\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            "HTTP/1.1 303 See Other\r\nLocation: /moved\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        ] {
            let (addr, seen) = serve(reply).await;
            assert_eq!(send(addr).await, 1, "a failure: {reply}");
            assert_eq!(
                seen.lock().unwrap().len(),
                1,
                "neither followed nor retried"
            );
        }
        let (addr, seen) = serve(
            "HTTP/1.1 308 Permanent Redirect\r\nLocation: /moved\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert_eq!(send(addr).await, 0);
        let seen = seen.lock().unwrap();
        assert!(seen[1].starts_with("POST /moved") && seen[1].contains("recovered"));
    }
}
