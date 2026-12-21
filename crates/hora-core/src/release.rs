//! Upstream release watch ("owner/repo v1.9.2 is out (running v1.9.1)").
//!
//! A monitor says which project it runs - on GitHub (`release.github`) or on
//! a Gitea or Forgejo instance (`release.gitea`, `release.forgejo`) - and how
//! the running version is known: written down, or asked of the service itself.
//! The project's latest published release comes from the forge's REST API,
//! which leaves drafts and prereleases out by itself. GitHub allows anonymous
//! calls 60 an hour per address, so the watcher gates on the stored
//! `checked_at` rather than asking on each tick.
//!
//! Gitea and Forgejo speak one API. A repository there that publishes no
//! release (many only push tags) is watched by its tags instead: the highest
//! one that is a plain version.

use crate::db::Store;
use hora_notify::Event;
use serde_json_path::JsonPath;
use tracing::{info, warn};

use crate::config::{Config, ForgeRepo, Parsed, ReleaseWatch, Upstream};
use crate::db;
use crate::http::{MAX_JSON_BYTES, get_json_following, read_all_capped};
use crate::notifications::Notifiers;

/// GitHub's REST API, repositories.
const API: &str = "https://api.github.com/repos";

/// How many redirects to follow: the forges answer a renamed or transferred
/// repository with a 301 (followed by hand, whatever the client's policy).
const MAX_REDIRECTS: usize = 3;

/// How many of a repository's tags are read when it publishes no release:
/// one page, the most a Gitea or Forgejo instance gives by default. They come
/// newest first, so the highest version is among them.
const TAGS_READ: usize = 50;

/// The longest text taken for a version: an answer that is not a version (an
/// HTML error page) must not end up whole in an alert.
const MAX_VERSION_LEN: usize = 64;

/// The longest address taken for a release's page: it is stored and sent in
/// alerts like the version.
const MAX_URL_LEN: usize = 2048;

/// Ask a forge for a project's latest release at most this often. Under the
/// watcher's 12-hour tick, so every tick asks; over a restart loop, so a
/// crashing daemon does not spend GitHub's 60 anonymous requests an hour.
const RELEASE_CHECK_SECS: i64 = 6 * 3600;

/// A published release: its tag, the page that carries its notes, and the
/// notes themselves (Markdown, empty when the release has none).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Release {
    pub tag: String,
    pub url: String,
    pub notes: String,
}

/// The latest published release of the project at `upstream`.
///
/// # Errors
///
/// Returns an error if the lookup fails or the project has nothing to tell a
/// version by: see [`latest`] and [`latest_on_forge`].
pub(crate) async fn latest_of(
    client: &reqwest::Client,
    upstream: &Upstream,
) -> anyhow::Result<Release> {
    match upstream {
        Upstream::GitHub(project) => latest(client, project).await,
        Upstream::Forge(repo) => latest_on_forge(client, repo).await,
    }
}

/// The latest published release of `project` (`owner/repo`) on GitHub.
///
/// # Errors
///
/// Returns an error if the lookup fails (network, rate limit, an unknown
/// repository) or the project has published no release: tags alone are not
/// releases.
pub(crate) async fn latest(client: &reqwest::Client, project: &str) -> anyhow::Result<Release> {
    let url = format!("{API}/{project}/releases/latest");
    let headers = [
        (
            reqwest::header::ACCEPT.as_str(),
            "application/vnd.github+json",
        ),
        ("X-GitHub-Api-Version", "2022-11-28"),
    ];
    let body = match get_json_following(client, &url, &headers, MAX_REDIRECTS).await? {
        Ok(body) => body,
        Err(reqwest::StatusCode::NOT_FOUND) => anyhow::bail!(
            "no such repository, or no published release (tags alone are not releases)"
        ),
        Err(status) => anyhow::bail!("GitHub answered HTTP {status}"),
    };
    release_of(&body).ok_or_else(|| anyhow::anyhow!("no usable tag_name in GitHub's answer"))
}

/// The latest published release of a repository on a Gitea or Forgejo
/// instance, or the highest of its version tags when it publishes none.
///
/// # Errors
///
/// Returns an error if the lookup fails (network, an unknown repository, an
/// address that is not a Gitea or Forgejo instance) or the repository has
/// neither a published release nor a tag that is a plain version.
pub(crate) async fn latest_on_forge(
    client: &reqwest::Client,
    repo: &ForgeRepo,
) -> anyhow::Result<Release> {
    let headers = [(reqwest::header::ACCEPT.as_str(), "application/json")];
    let url = format!("{}/releases/latest", repo.api);
    match get_json_following(client, &url, &headers, MAX_REDIRECTS).await? {
        Ok(body) => {
            return release_of(&body)
                .ok_or_else(|| anyhow::anyhow!("no usable tag_name in the answer of {url}"));
        }
        // No published release, no such repository, or an instance older
        // than this endpoint: the tags tell which.
        Err(reqwest::StatusCode::NOT_FOUND) => {}
        Err(status) => anyhow::bail!("{url} answered HTTP {status}"),
    }
    let url = format!("{}/tags?limit={TAGS_READ}", repo.api);
    let body = match get_json_following(client, &url, &headers, MAX_REDIRECTS).await? {
        Ok(body) => body,
        Err(reqwest::StatusCode::NOT_FOUND) => anyhow::bail!(
            "no such repository at {} (or not a Gitea or Forgejo instance)",
            repo.page
        ),
        Err(status) => anyhow::bail!("{url} answered HTTP {status}"),
    };
    let tag = highest_tag(&body)
        .ok_or_else(|| anyhow::anyhow!("no published release and no version tag"))?;
    Ok(Release {
        url: format!("{}/src/tag/{tag}", repo.page),
        tag,
        notes: String::new(),
    })
}

/// The highest version among the tags of a Gitea or Forgejo tag list: only
/// tags that are a plain version count (`v1.9.2`, `34.1.0`), so that neither
/// a prerelease (`v2.0.0-rc1`) nor a marker (`2025.1-eom`) passes for one.
fn highest_tag(body: &serde_json::Value) -> Option<String> {
    body.as_array()?
        .iter()
        .take(TAGS_READ)
        .filter_map(|tag| tag.get("name")?.as_str())
        .filter(|name| name.len() <= MAX_VERSION_LEN)
        .filter_map(|name| plain_version(name).map(|version| (version, name)))
        .reduce(|highest, tag| {
            if is_higher(&tag.0, &highest.0) {
                tag
            } else {
                highest
            }
        })
        .map(|(_, name)| name.to_owned())
}

/// The numbers of a tag that is nothing but a version: an optional `v`, then
/// dotted numbers to the end.
fn plain_version(tag: &str) -> Option<Vec<u64>> {
    let digits = tag.strip_prefix(['v', 'V']).unwrap_or(tag);
    let dotted = !digits.is_empty()
        && digits.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        && !digits.starts_with('.')
        && !digits.ends_with('.');
    dotted.then(|| numbers(tag)).flatten()
}

/// The tag, page and notes of a release object of GitHub's API - and of
/// Gitea's and Forgejo's, which name these fields the same. `None` without a
/// tag, or with one too long to be a version.
fn release_of(body: &serde_json::Value) -> Option<Release> {
    let tag = body.get("tag_name")?.as_str()?.trim();
    let url = body.get("html_url")?.as_str()?;
    let notes = body.get("body").and_then(serde_json::Value::as_str);
    let bounded = tag.len() <= MAX_VERSION_LEN && url.len() <= MAX_URL_LEN;
    (!tag.is_empty() && bounded).then(|| Release {
        tag: tag.to_owned(),
        url: url.to_owned(),
        notes: notes.unwrap_or_default().to_owned(),
    })
}

/// The version that runs: the configured literal, or what the service answers
/// at `current_url` (through `current_query` when it answers JSON).
///
/// # Errors
///
/// Returns an error if the service cannot be asked, or answers no version. It
/// names `current_url` with its secrets masked: these errors are logged.
pub(crate) async fn running(
    client: &reqwest::Client,
    watch: &ReleaseWatch,
) -> anyhow::Result<String> {
    if let Some(current) = &watch.current {
        return Ok(current.trim().to_owned());
    }
    let Some(url) = &watch.current_url else {
        // Config validation requires one of the two.
        anyhow::bail!("neither current nor current_url");
    };
    let shown = crate::config::redact_url_secrets(url);
    let response =
        client.get(url).send().await.map_err(|err| {
            anyhow::Error::from(err.without_url()).context(format!("asking {shown}"))
        })?;
    let status = response.status();
    anyhow::ensure!(status.is_success(), "{shown} answered HTTP {status}");
    let body = read_all_capped(response, MAX_JSON_BYTES).await?;
    // A malformed query never gets here: validation refuses it at load.
    let query = watch.current_query.as_ref().and_then(Parsed::get);
    version_in(&String::from_utf8_lossy(&body), query)
        .ok_or_else(|| anyhow::anyhow!("no version in the answer of {shown}"))
}

/// The version inside a service's answer: the first node `query` matches in a
/// JSON document, or without a query the first line of the text.
fn version_in(body: &str, query: Option<&JsonPath>) -> Option<String> {
    let version = match query {
        Some(path) => {
            let value: serde_json::Value = serde_json::from_str(body).ok()?;
            match path.query(&value).first()? {
                serde_json::Value::String(text) => text.trim().to_owned(),
                serde_json::Value::Number(number) => number.to_string(),
                _ => return None,
            }
        }
        None => body.lines().next()?.trim().to_owned(),
    };
    (!version.is_empty() && version.len() <= MAX_VERSION_LEN).then_some(version)
}

/// Whether `latest` is a newer version than `current`.
///
/// Versions are compared by their leading numbers ("v1.9.2", "1.9.2" and
/// "1.9.2 (a1b2c3)" are one version; "1.9" is "1.9.0"), which is what release
/// tags and the versions services report agree on. When either side has no
/// leading number ("release-42", "nightly"), any difference counts: better one
/// alert to look at than a release missed. With the same numbers, a release
/// is newer than its own prereleases ("1.9.2" than "1.9.2-rc1").
pub(crate) fn is_newer(latest: &str, current: &str) -> bool {
    match (numbers(latest), numbers(current)) {
        (Some(latest_numbers), Some(current_numbers)) => {
            is_higher(&latest_numbers, &current_numbers)
                || (!is_higher(&current_numbers, &latest_numbers)
                    && is_prerelease(current)
                    && !is_prerelease(latest))
        }
        _ => latest.trim() != current.trim(),
    }
}

/// Whether the numbers of one version are above another's, the shorter one
/// read with zeros after it ("1.9" is "1.9.0").
fn is_higher(version: &[u64], than: &[u64]) -> bool {
    let width = version.len().max(than.len());
    let at = |numbers: &[u64], index: usize| numbers.get(index).copied().unwrap_or(0);
    (0..width)
        .map(|index| at(version, index).cmp(&at(than, index)))
        .find(|order| order.is_ne())
        .is_some_and(std::cmp::Ordering::is_gt)
}

/// Whether what follows a version's numbers marks a prerelease: a known word
/// ("-rc1", ".dev0", "-beta.2") or Python's short form ("0b3"). Anything else
/// - a commit, a build number, a distribution - says nothing of the sort.
fn is_prerelease(version: &str) -> bool {
    const MARKERS: [&str; 9] = [
        "alpha",
        "beta",
        "rc",
        "pre",
        "preview",
        "prerelease",
        "dev",
        "nightly",
        "snapshot",
    ];
    let (numbers, rest) = split_numbers(version);
    let rest = rest.to_ascii_lowercase();
    let (word, after) = {
        let word = rest.trim_start_matches(['-', '_', '~']);
        let end = word
            .find(|c: char| !c.is_ascii_alphabetic())
            .unwrap_or(word.len());
        word.split_at(end)
    };
    let short = matches!(word, "a" | "b")
        && rest.starts_with(word)
        && !numbers.ends_with('.')
        && after.starts_with(|c: char| c.is_ascii_digit());
    short || MARKERS.contains(&word)
}

/// A version's leading digits and dots, past an optional `v`, and the rest.
fn split_numbers(version: &str) -> (&str, &str) {
    let version = version.trim();
    let version = version.strip_prefix(['v', 'V']).unwrap_or(version);
    let end = version
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(version.len());
    version.split_at(end)
}

/// The leading dotted numbers of a version, past an optional `v`.
fn numbers(version: &str) -> Option<Vec<u64>> {
    let parts: Option<Vec<u64>> = split_numbers(version)
        .0
        .trim_end_matches('.')
        .split('.')
        .map(|part| part.parse().ok())
        .collect();
    parts.filter(|parts| !parts.is_empty())
}

/// One pass of the release watches: for each monitor with a `release`, refresh
/// the project's latest release (gated on the stored `checked_at`), learn the
/// version that runs, and alert when the first is newer - once per release,
/// the release alerted for being stored once a channel accepted the alert
/// (see [`crate::alert_once::delivered`]), so a restart does not repeat it and
/// a failed one is retried.
/// Muted during maintenance without being recorded, like the certificate and
/// domain expiries.
pub(crate) async fn check_releases(
    store: &Store,
    snapshot: &Config,
    notifier: &Notifiers,
    client: &reqwest::Client,
    now: i64,
) {
    for monitor in &snapshot.monitors {
        let Some(watch) = &monitor.release else {
            continue;
        };
        let stored = match db::release_watch(store, &monitor.id).await {
            Ok(stored) => stored,
            Err(err) => {
                warn!(monitor = %monitor.id, "failed to read release watch: {err:#}");
                continue;
            }
        };
        // Validation leaves no watch without its one upstream.
        let Some(upstream) = watch.upstream() else {
            continue;
        };
        let project = upstream.project();
        // Another project in the config asks again immediately.
        let stored = stored.filter(|stored| stored.project == upstream.key());
        let (latest, url, alerted) = match stored {
            Some(stored) if now - stored.checked_at < RELEASE_CHECK_SECS => {
                (stored.latest, stored.url, stored.notified)
            }
            stored => match crate::release::latest_of(client, &upstream).await {
                Ok(release) => {
                    if let Err(err) = db::upsert_release_watch(
                        store,
                        &monitor.id,
                        upstream.key(),
                        &release.tag,
                        &release.url,
                        now,
                    )
                    .await
                    {
                        warn!(monitor = %monitor.id, "failed to store release watch: {err:#}");
                    }
                    info!(monitor = %monitor.id, project = %upstream.key(), latest = %release.tag, "checked latest release");
                    (release.tag, release.url, stored.and_then(|s| s.notified))
                }
                Err(err) => {
                    warn!(monitor = %monitor.id, project = %upstream.key(), "release check failed: {err:#}");
                    continue;
                }
            },
        };
        let current = match crate::release::running(client, watch).await {
            Ok(current) => current,
            Err(err) => {
                warn!(monitor = %monitor.id, "could not learn the running version: {err:#}");
                continue;
            }
        };
        if !crate::release::is_newer(&latest, &current)
            || alerted.as_deref() == Some(latest.as_str())
            || crate::scheduler::muted_under(store, snapshot, &monitor.id).await
        {
            continue;
        }
        let event = Event::ReleaseAvailable(hora_notify::Release {
            monitor: &monitor.name,
            project,
            current: &current,
            latest: &latest,
            url: &url,
            notes: None,
        });
        // Recorded only once a channel accepted it: an alert that failed
        // everywhere is sent again at the next sweep.
        if crate::alert_once::dispatch(notifier, event, monitor.notify.as_deref(), &monitor.id)
            .await
            && let Err(err) = db::mark_release_notified(store, &monitor.id, &latest).await
        {
            warn!(monitor = %monitor.id, "failed to record the release alert: {err:#}");
        }
    }
}

/// The answer parsing and the version comparison for the fuzz targets in
/// `fuzz/` (built with `--cfg fuzzing` only).
#[cfg(fuzzing)]
#[doc(hidden)]
pub mod fuzz {
    use serde_json_path::JsonPath;

    /// [`super::release_of`], as `(tag, url, notes)`.
    #[must_use]
    pub fn release_of(body: &serde_json::Value) -> Option<(String, String, String)> {
        super::release_of(body).map(|release| (release.tag, release.url, release.notes))
    }

    /// [`super::highest_tag`].
    #[must_use]
    pub fn highest_tag(body: &serde_json::Value) -> Option<String> {
        super::highest_tag(body)
    }

    /// [`super::version_in`].
    #[must_use]
    pub fn version_in(body: &str, query: Option<&JsonPath>) -> Option<String> {
        super::version_in(body, query)
    }

    /// [`super::is_newer`].
    #[must_use]
    pub fn is_newer(latest: &str, current: &str) -> bool {
        super::is_newer(latest, current)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_release_is_newer_than_its_prereleases() {
        for running in [
            "1.9.2-rc1",
            "v1.9.2-beta.2",
            "1.9.2.dev0",
            "1.9.2b3",
            "1.9.2-SNAPSHOT",
            "1.9.2rc1 (a1b2c3)",
        ] {
            assert!(is_newer("v1.9.2", running), "{running}");
            assert!(!is_newer("v1.9.1", running), "{running}");
        }
        // Not prereleases: a commit, a build, a distribution, a letter patch.
        for running in [
            "1.9.2 (b1b2c3)",
            "1.9.2-1",
            "1.9.2+rc",
            "1.9.2-ubuntu",
            "1.9.2-b12",
            "1.9.2b",
            "1.9.2-devel-libs",
        ] {
            assert!(!is_newer("v1.9.2", running), "{running}");
        }
        assert!(!is_newer("1.9.2-rc2", "1.9.2-rc1"));
        assert!(!is_newer("1.9.2-rc1", "1.9.2"));
    }

    #[test]
    fn a_release_too_long_to_be_one_is_refused() {
        let release = |tag: &str, url: &str| {
            release_of(&serde_json::json!({ "tag_name": tag, "html_url": url }))
        };
        assert!(release("v1.2.3", "https://x.example/r").is_some());
        assert!(release(&"9".repeat(65), "https://x.example/r").is_none());
        assert!(release("v1.2.3", &format!("https://x.example/{}", "r".repeat(3000))).is_none());
    }

    /// What goes wrong while asking the service is logged: never with the
    /// credentials of its address.
    #[tokio::test]
    async fn an_error_never_shows_the_secrets_of_current_url() {
        let refusing = crate::testing::webhook_refusing().await;
        let closed = "http://127.0.0.1:1/hook".to_owned();
        let client = crate::http::client(None).unwrap();
        for (base, expected) in [(refusing, "HTTP 400"), (closed, "asking http")] {
            let url = format!(
                "{}?api_key=s3cr3t",
                base.replace("http://", "http://user:hunter2@")
            );
            let mut config = watching("http://127.0.0.1:1/");
            let mut watch = config.monitors.remove(0).release.unwrap();
            watch.current = None;
            watch.current_url = Some(url);
            let err = format!("{:#}", running(&client, &watch).await.unwrap_err());
            assert!(err.contains(expected), "{err}");
            assert!(!err.contains("s3cr3t") && !err.contains("hunter2"), "{err}");
        }
    }

    fn watching(hook: &str) -> Config {
        crate::config::parse(&format!(
            r#"
            [page]
            [server]
            [[monitors]]
            id = "chat"
            name = "Chat"
            target = "https://localhost:1/"
            interval_secs = 60
            timeout_secs = 5
            release = {{ github = "owner/repo", current = "v1.9.1" }}
            [[channels]]
            name = "hook"
            type = "webhook"
            url = "{hook}"
            "#
        ))
        .expect("config")
    }

    /// The stored release is fresh (no call to GitHub) and newer than the
    /// literal `current`: only the alert policy runs.
    #[tokio::test]
    async fn a_release_alert_is_recorded_only_once_delivered() {
        let store = Store::in_memory().await;
        let client = crate::http::client(None).unwrap();
        let now = 1_800_000_000;
        db::upsert_release_watch(&store, "chat", "owner/repo", "v1.9.2", "https://x/r", now)
            .await
            .unwrap();
        let recorded = || async {
            let stored = db::release_watch(&store, "chat").await.unwrap();
            stored.and_then(|stored| stored.notified)
        };

        let refusing = watching(&crate::testing::webhook_refusing().await);
        let notifier = crate::notifications::shared(&refusing, &client);
        check_releases(&store, &refusing, &notifier, &client, now).await;
        assert_eq!(recorded().await, None, "a failed alert must stay owed");

        let (hook, posts) = crate::testing::webhook_sink().await;
        let working = watching(&hook);
        let notifier = crate::notifications::shared(&working, &client);
        check_releases(&store, &working, &notifier, &client, now).await;
        check_releases(&store, &working, &notifier, &client, now).await;
        assert_eq!(crate::testing::events(&posts), ["release_available"]);
        assert_eq!(recorded().await.as_deref(), Some("v1.9.2"));
    }

    /// A Gitea or Forgejo instance on 127.0.0.1 answering each path of its
    /// API with what `routes` holds, and a 404 otherwise. Returns its address.
    async fn forge(routes: &'static [(&'static str, &'static str)]) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = vec![0; 4096];
                let read = stream.read(&mut request).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&request[..read]).into_owned();
                let path = request.split(' ').nth(1).unwrap_or_default();
                let (status, body) = routes
                    .iter()
                    .find(|(route, _)| *route == path)
                    .map_or(("404 Not Found", r#"{"message":"not found"}"#), |route| {
                        ("200 OK", route.1)
                    });
                let answer = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(answer.as_bytes()).await;
            }
        });
        address
    }

    fn repo(instance: &str) -> ForgeRepo {
        let watch = ReleaseWatch {
            github: None,
            gitea: None,
            forgejo: Some(format!("{instance}/forgejo/forgejo")),
            current: Some("v1".to_owned()),
            current_url: None,
            current_query: None,
        };
        match watch.upstream() {
            Some(Upstream::Forge(repo)) => repo,
            other => panic!("not a forge: {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_forge_tells_its_latest_release() {
        let instance = forge(&[(
            "/api/v1/repos/forgejo/forgejo/releases/latest",
            r#"{"tag_name":"v17.0.3","html_url":"https://codeberg.org/forgejo/forgejo/releases/tag/v17.0.3","body":"notes","draft":false,"prerelease":false}"#,
        )])
        .await;
        let client = crate::http::client(None).unwrap();
        let release = latest_on_forge(&client, &repo(&instance)).await.unwrap();
        assert_eq!(release.tag, "v17.0.3");
        assert_eq!(
            release.url,
            "https://codeberg.org/forgejo/forgejo/releases/tag/v17.0.3"
        );
    }

    /// What opendev.org answers for the repositories of `OpenStack`: no release at
    /// all, and tags in no order of version.
    #[tokio::test]
    async fn a_forge_without_releases_is_watched_by_its_tags() {
        let instance = forge(&[(
            "/api/v1/repos/forgejo/forgejo/tags?limit=50",
            r#"[{"name":"34.1.0"},{"name":"32.3.0"},{"name":"2025.1-eom"},{"name":"35.0.0rc1"},{"name":"34.0.0"}]"#,
        )])
        .await;
        let client = crate::http::client(None).unwrap();
        let release = latest_on_forge(&client, &repo(&instance)).await.unwrap();
        assert_eq!(release.tag, "34.1.0");
        assert_eq!(
            release.url,
            format!("{instance}/forgejo/forgejo/src/tag/34.1.0")
        );
        assert_eq!(release.notes, "");
    }

    #[tokio::test]
    async fn a_forge_with_nothing_to_watch_says_which() {
        let client = crate::http::client(None).unwrap();
        let unknown = forge(&[]).await;
        let err = latest_on_forge(&client, &repo(&unknown)).await.unwrap_err();
        assert!(err.to_string().contains("no such repository"), "{err}");

        let untagged = forge(&[(
            "/api/v1/repos/forgejo/forgejo/tags?limit=50",
            r#"[{"name":"nightly"}]"#,
        )])
        .await;
        let err = latest_on_forge(&client, &repo(&untagged))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("no version tag"), "{err}");
    }

    #[test]
    fn the_highest_tag_is_a_plain_version() {
        let tags = |names: &[&str]| {
            let tags: Vec<_> = names
                .iter()
                .map(|name| serde_json::json!({ "name": name, "id": "abc" }))
                .collect();
            highest_tag(&serde_json::Value::Array(tags))
        };
        assert_eq!(
            tags(&["v1.9.2", "v1.10.0", "v1.9.10"]).as_deref(),
            Some("v1.10.0")
        );
        // Neither a prerelease nor a marker passes for a version.
        assert_eq!(
            tags(&["v2.0.0-rc1", "2025.1-eom", "v1.9", "1.8.7"]).as_deref(),
            Some("v1.9")
        );
        // Of two spellings of one version, the first listed (the newest).
        assert_eq!(tags(&["1.9", "v1.9.0"]).as_deref(), Some("1.9"));
        assert_eq!(tags(&["nightly", "v", "1.", ".1", "v1..2"]), None);
        assert_eq!(tags(&[]), None);
        assert_eq!(highest_tag(&serde_json::json!({ "message": "x" })), None);
        assert_eq!(highest_tag(&serde_json::json!([{ "name": 1 }, "x"])), None);
    }

    #[test]
    fn a_later_release_is_newer_whatever_the_spelling() {
        assert!(is_newer("v1.9.2", "v1.9.1"));
        assert!(is_newer("v1.9.2", "1.9.1"));
        assert!(is_newer("1.10.0", "1.9.9"));
        assert!(is_newer("v2.0", "1.99.99"));
        assert!(is_newer("26.7.4", "26.7.3 (build 1234)"));
    }

    #[test]
    fn the_same_or_an_older_release_is_not() {
        assert!(!is_newer("v1.9.2", "1.9.2"));
        assert!(!is_newer("v1.9", "1.9.0"));
        assert!(!is_newer("v1.9.1", "v1.9.2"));
        // Running ahead of the latest release (a build of main): nothing to say.
        assert!(!is_newer("v1.9.2", "1.10.0-dev"));
        assert!(!is_newer("1.9.2", "1.9.2 (a1b2c3)"));
    }

    #[test]
    fn without_numbers_any_difference_counts() {
        assert!(is_newer("release-43", "release-42"));
        assert!(!is_newer("nightly", " nightly "));
        assert!(is_newer("v1.2.3", "stable"));
    }

    #[test]
    fn reads_the_release_of_githubs_answer() {
        let body = serde_json::json!({
            "tag_name": "v1.9.2",
            "html_url": "https://github.com/matrix-construct/tuwunel/releases/tag/v1.9.2",
            "prerelease": false
        });
        assert_eq!(
            release_of(&body),
            Some(Release {
                tag: "v1.9.2".to_owned(),
                url: "https://github.com/matrix-construct/tuwunel/releases/tag/v1.9.2".to_owned(),
                notes: String::new(),
            })
        );
        assert_eq!(
            release_of(&serde_json::json!({ "message": "Not Found" })),
            None
        );
        assert_eq!(
            release_of(&serde_json::json!({ "tag_name": " ", "html_url": "x" })),
            None
        );
    }

    #[test]
    fn finds_the_version_a_service_answers() {
        let path = |query: &str| JsonPath::parse(query).expect("valid query");
        let json = r#"{"server":{"name":"Tuwunel","version":"1.9.1"}}"#;
        assert_eq!(
            version_in(json, Some(&path("$.server.version"))).as_deref(),
            Some("1.9.1")
        );
        assert_eq!(
            version_in(r#"{"v": 42}"#, Some(&path("$.v"))).as_deref(),
            Some("42")
        );
        // What a Matrix homeserver answers on /_matrix/client/versions (MSC4383).
        let matrix = r#"{"versions":["v1.19"],"net.zemos.msc4383.server":{"name":"Tuwunel","version":"1.9.1"}}"#;
        assert_eq!(
            version_in(matrix, Some(&path("$['net.zemos.msc4383.server'].version"))).as_deref(),
            Some("1.9.1")
        );
        assert_eq!(version_in("1.12.27\n", None).as_deref(), Some("1.12.27"));
        // Not a version: nothing matched, not JSON, an object, an HTML page.
        assert_eq!(version_in(json, Some(&path("$.nope"))), None);
        assert_eq!(version_in("<html>", Some(&path("$.v"))), None);
        assert_eq!(version_in(json, Some(&path("$.server"))), None);
        assert_eq!(version_in(&"x".repeat(MAX_VERSION_LEN + 1), None), None);
        assert_eq!(version_in("", None), None);
    }
}
