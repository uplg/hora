//! The operator's view of the mesh (`/watchers`): this node's health, every
//! configured peer as this node sees it (the `/healthz` data), how the
//! confirmations went over 30 days, and each shared service from each place.
//! Operator only: heartbeats, raw verdicts and who watches whom never reach
//! a public page (a peer's name does, beside its view of a shared service).

use std::fmt::Write as _;

use hora_core::config::Config;
use hora_core::db::Incident;
use hora_core::mesh::wire::{HealthReport, HealthStatus, PeerState};

use crate::display::DisplayState;
use crate::layout::{Chrome, ms};
use crate::page::{Document, glyph, raw, state};
use crate::render::{OWL_PARTS as OWL, coord, owl};
use crate::summary::Summary;
use maud::{Html, html};

/// Services listed in the per-place table, disagreements first.
const MATRIX_ROWS: usize = 60;

pub(crate) struct WatchersTemplate {
    pub(crate) chrome: Chrome,
    pub(crate) page: WatchersPage,
}

impl WatchersTemplate {
    /// The mesh as a picture, and the nodes one by one.
    fn mesh(&self) -> Html {
        let page = &self.page;
        html! {
            div.meshgrid {
                section.panel aria-labelledby="mp" {
                    div.panel-head {
                        h2 id="mp" { "The mesh" }
                        span.aside { "As this node sees it" }
                    }
                    (page.map)
                    div.key {
                        span { i {} "Heartbeats flowing" }
                        span { i.t {} "No heartbeat lately" }
                        span { i.e {} "Heartbeats sent, not watched back" }
                    }
                }
                section aria-labelledby="nd" {
                    div.section-head { h2 id="nd" { "Nodes" } }
                    ul.nodes {
                        @for node in &page.nodes {
                            li class={ "node " (node.state) } {
                                (node.owl)
                                span.n { (node.name) small { (node.id) } }
                                span.s { (state(node.state, node.word)) }
                                span.d { (node.detail) }
                            }
                        }
                    }
                }
            }
        }
    }

    /// Each shared service as each place sees it.
    fn matrix(&self) -> Html {
        let page = &self.page;
        html! {
            div.tw.panel.table tabindex="0" role="region" aria-labelledby="lx" {
                table.mx {
                    thead { tr {
                        th scope="col" { "Service" }
                        @for column in &page.columns { th scope="col" { (column) } }
                    } }
                    tbody {
                        @for row in &page.rows {
                            tr class=[row.disagree.then_some("disagree")] {
                                th scope="row" { (row.name) }
                                @for (state, text) in &row.cells {
                                    td {
                                        (glyph(state))
                                        @if *state == "up" { (text) }
                                        @else { span class={ "word " (state) } { (text) } }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            @if page.rows_more > 0 {
                p.more { "And " (page.rows_more) " more services watched from several places." }
            }
        }
    }

    pub(crate) fn render(&self) -> String {
        let (chrome, page) = (&self.chrome, &self.page);
        let tile = |key: &str, value: usize, note: Html| {
            html! {
                div.tile { span.k { (key) } span.v { (value) } span.n { (note) } }
            }
        };
        let main = html! {
            main id="main" class="page" {
                nav.crumbs aria-label="Breadcrumb" {
                    a href={ "/" (raw(chrome.q())) } { "Status" }
                    span.sep aria-hidden="true" { "/" }
                    span aria-current="page" { "Watchers" }
                }
                div.title {
                    h1 { "Watchers" }
                    span class={ "state-big " (page.state) } { (state(page.state, &page.state_word)) }
                }
                p.lede { (page.lede) }
                (self.mesh())
                section.section aria-labelledby="cf" {
                    div.section-head {
                        h2 id="cf" { "Confirmations, last 30 days" }
                        span.fact { "When this node sees a service down, it asks the others first" }
                    }
                    div.stats {
                        (tile("Asked", page.asked, html! { "times this node saw a service down" }))
                        (tile("Confirmed", page.confirmed, state("down", "Real outages")))
                        (tile("Local only", page.local, state("degraded", "Network near this node")))
                        (tile("No answer", page.unconfirmed, state("none", "No peer could tell")))
                    }
                }
                section.section aria-labelledby="lx" {
                    div.section-head {
                        h2 id="lx" { "Each service, from each place" }
                        span.fact { "Typical answer time over 24 h" }
                    }
                    @if page.rows.is_empty() {
                        p.quiet-line {
                            (glyph("none"))
                            "No peer shares its view of these services yet. Peers report what they watch too, once they can be asked ("
                            code { "/api/peer/monitors" }
                            ")."
                        }
                    } @else {
                        (self.matrix())
                    }
                }
            }
        };
        Document::new(
            chrome,
            format!("Watchers · {} status", chrome.site),
            "The Hora mesh: who watches what, and each other.".to_owned(),
            main,
        )
        .render()
    }
}

pub(crate) struct WatchersPage {
    /// The headline chip: `up` "All well", or how many links are broken.
    pub(crate) state: &'static str,
    pub(crate) state_word: String,
    pub(crate) lede: String,
    pub(crate) map: Html,
    pub(crate) nodes: Vec<Node>,
    pub(crate) asked: usize,
    pub(crate) confirmed: usize,
    pub(crate) local: usize,
    pub(crate) unconfirmed: usize,
    pub(crate) columns: Vec<String>,
    pub(crate) rows: Vec<MatrixRow>,
    pub(crate) rows_more: usize,
}

pub(crate) struct Node {
    pub(crate) owl: Html,
    pub(crate) name: String,
    pub(crate) id: String,
    pub(crate) state: &'static str,
    pub(crate) word: &'static str,
    pub(crate) detail: String,
}

pub(crate) struct MatrixRow {
    pub(crate) name: String,
    pub(crate) disagree: bool,
    pub(crate) cells: Vec<(&'static str, String)>,
}

/// One peer as this node sees it.
struct PeerLink {
    name: String,
    id: String,
    state: &'static str,
    word: &'static str,
    detail: String,
    label: String,
    link: &'static str,
}

/// An age at a human size: `21 s`, `6 min`, `3 h`, `3 d`
/// ([`hora_core::fmt::elapsed`]; a clock skew cannot make it negative).
fn ago(secs: i64) -> String {
    hora_core::fmt::elapsed(secs.max(0).unsigned_abs())
}

// One flat assembly of the page's parts; splitting it would only scatter it.
#[allow(clippy::too_many_lines)]
pub(crate) fn build(
    config: &Config,
    health: &HealthReport,
    summary: &Summary,
    incidents: &[Incident],
) -> WatchersPage {
    let healthy = health.status == HealthStatus::Ok;
    let self_name = health.id.clone().unwrap_or_else(|| "This Hora".to_owned());
    let pinged = config
        .peers
        .iter()
        .filter(|peer| peer.ping_url.is_some())
        .count();
    let mut self_detail = match (health.scheduler_ok, health.db_ok) {
        (true, true) => "Scheduler ticking, database writable.".to_owned(),
        (false, true) => format!(
            "The scheduler has not ticked for {}.",
            ago(health.last_tick_age.max(0))
        ),
        (true, false) => "The database does not answer.".to_owned(),
        (false, false) => "Scheduler stalled and database not answering.".to_owned(),
    };
    if !health.probes_ok {
        self_detail
            .push_str(" Checks are being skipped: this host is out of file descriptors or memory.");
    }
    if pinged > 0 {
        let _ = write!(
            self_detail,
            " Sends heartbeats to {pinged} peer{}.",
            if pinged == 1 { "" } else { "s" }
        );
    }

    let links: Vec<PeerLink> = config
        .peers
        .iter()
        .map(|peer| {
            let seen = health.peers.get(&peer.id);
            let shared = summary
                .monitors
                .iter()
                .filter(|monitor| monitor.vantages.iter().any(|v| v.peer == peer.name))
                .count();
            let mut detail;
            let (state, word, label, link) = match seen {
                Some(seen) if seen.state == PeerState::Up => {
                    detail = format!("Last heartbeat {} ago.", ago(seen.age));
                    (
                        "up",
                        "Well",
                        format!("heartbeat {} ago", ago(seen.age)),
                        "link",
                    )
                }
                Some(seen) if seen.state == PeerState::Down => {
                    detail = if seen.age >= 0 {
                        format!("No heartbeat here for {}. ", ago(seen.age))
                    } else {
                        "No heartbeat here. ".to_owned()
                    };
                    detail.push_str("Down, or the route between the two is broken.");
                    (
                        "down",
                        "Silent",
                        if seen.age >= 0 {
                            format!("no heartbeat for {}", ago(seen.age))
                        } else {
                            "no heartbeat".to_owned()
                        },
                        "link split",
                    )
                }
                Some(_) => {
                    detail = "Never heard from yet.".to_owned();
                    (
                        "none",
                        "Not heard yet",
                        "never heard".to_owned(),
                        "link split",
                    )
                }
                None => {
                    detail = if peer.ping_url.is_some() {
                        "Not watched from here; this node sends it heartbeats.".to_owned()
                    } else {
                        "Not watched from here.".to_owned()
                    };
                    (
                        "none",
                        "Not watched",
                        if peer.ping_url.is_some() {
                            "heartbeats sent".to_owned()
                        } else {
                            "not watched".to_owned()
                        },
                        "link out",
                    )
                }
            };
            if shared > 0 {
                let _ = write!(
                    detail,
                    " Shares its view of {shared} service{}.",
                    if shared == 1 { "" } else { "s" }
                );
            }
            PeerLink {
                name: peer.name.clone(),
                id: peer.id.clone(),
                state,
                word,
                detail,
                label,
                link,
            }
        })
        .collect();

    // A watched peer never heard from is as silent as one that stopped.
    let broken = links
        .iter()
        .filter(|link| link.state == "down" || link.word == "Not heard yet")
        .count();
    let (state, state_word) = if !healthy {
        ("degraded", "This node is not healthy".to_owned())
    } else if broken > 0 {
        (
            "degraded",
            format!("{broken} peer{} silent", if broken == 1 { "" } else { "s" }),
        )
    } else {
        ("up", "All well".to_owned())
    };

    let mut nodes = vec![Node {
        owl: owl(if healthy { "up" } else { "degraded" }, 44),
        name: self_name.clone(),
        id: "this node".to_owned(),
        state: if healthy { "up" } else { "degraded" },
        word: if healthy { "Well" } else { "Unwell" },
        detail: self_detail,
    }];
    nodes.extend(links.iter().map(|link| Node {
        owl: owl(link.state, 44),
        name: link.name.clone(),
        id: link.id.clone(),
        state: link.state,
        word: link.word,
        detail: link.detail.clone(),
    }));

    // The 30-day confirmations: what the peers said when this node saw a down.
    let since = jiff::Timestamp::now().as_second() - 30 * hora_core::SECONDS_PER_DAY;
    let verdicts: Vec<&str> = incidents
        .iter()
        .filter(|incident| incident.started_at >= since)
        .filter_map(|incident| incident.vantage.as_deref())
        .collect();
    let confirmed = verdicts
        .iter()
        .filter(|v| v.starts_with("confirmed down"))
        .count();
    let local = verdicts.iter().filter(|v| v.starts_with("seen UP")).count();
    let unconfirmed = verdicts
        .iter()
        .filter(|v| v.starts_with("no peer "))
        .count();

    let (columns, rows, rows_more) = matrix(summary);
    let total = 1 + links.len();
    WatchersPage {
        state,
        state_word,
        lede: if total == 1 {
            "1 Hora node watches your services, with no peer to ask before it calls an outage."
                .to_owned()
        } else {
            format!(
                "{total} Hora nodes watch your services and each other. Each one asks the others \
                 before it calls an outage."
            )
        },
        map: map(&self_name, healthy, &links),
        nodes,
        asked: verdicts.len(),
        confirmed,
        local,
        unconfirmed,
        columns,
        rows,
        rows_more,
    }
}

/// The mesh drawn: this node in the middle, each peer around it, the link
/// solid while heartbeats flow, dashed when they stopped. Only this node's
/// own links are known here (a peer's view of another peer is not).
fn map(self_name: &str, healthy: bool, links: &[PeerLink]) -> Html {
    // This node on the left, its peers fanned out on an arc to the right,
    // so no label sits on a link.
    const CX: f64 = 110.0;
    const CY: f64 = 190.0;
    /// From one peer to the next, at least: a node's ring and its name.
    const STEP: f64 = 100.0;
    let whole = |value: f64| format!("{value:.0}");
    let count = links.len();
    // As tall as the fan of peers needs, no taller: one peer sits level with
    // this node, and a fixed square left that drawing afloat in an empty card.
    let reach = if count > 1 {
        (STEP / 2.0 * coord(count - 1)).max(140.0)
    } else {
        0.0
    };
    let placed: Vec<(&PeerLink, f64, f64)> = links
        .iter()
        .enumerate()
        .map(|(index, link)| {
            // From -1, the top one, to 1: evenly down the arc.
            let along = if count > 1 {
                2.0 * coord(index) / coord(count - 1) - 1.0
            } else {
                0.0
            };
            let angle = std::f64::consts::FRAC_PI_3 * along;
            (link, CX + 330.0 * angle.cos(), CY + reach * along)
        })
        .collect();
    let label = if links.is_empty() {
        format!("{self_name} watches alone: no peer configured.")
    } else {
        let count = |word: &str| links.iter().filter(|link| link.word == word).count();
        let (silent, unheard) = (count("Silent"), count("Not heard yet"));
        let mut parts = Vec::new();
        if silent > 0 {
            parts.push(format!("{silent} sent no heartbeat lately"));
        }
        if unheard > 0 {
            parts.push(format!("{unheard} never heard from yet"));
        }
        if parts.is_empty() {
            parts.push(
                if count("Well") > 0 {
                    "heartbeats flow on every watched link"
                } else {
                    "none is watched from here"
                }
                .to_owned(),
            );
        }
        format!(
            "{self_name} and {} peer{}; {}.",
            links.len(),
            if links.len() == 1 { "" } else { "s" },
            parts.join(", ")
        )
    };
    let (top, height) = (CY - reach - 56.0, 2.0 * reach + 140.0);
    // A node of the mesh: a ring, its owl, its name.
    let node = |x: f64, y: f64, ring: &str, state: &str, name: &str, me: bool| {
        html! {
            g transform={ "translate(" (whole(x)) " " (whole(y)) ")" } {
                circle class=(ring) r="34" {}
                svg.owl data-state=(state) viewBox="6 6 40 40" width="48" height="48" x="-24" y="-26" {
                    (Html::from_already_escaped_const(OWL))
                }
                text.lab y="52" text-anchor="middle" { (name) }
                @if me { text.sub y="67" text-anchor="middle" { "this Hora" } }
            }
        }
    };
    html! {
        svg.map viewBox={ "0 " (whole(top)) " 560 " (whole(height)) } role="img" aria-label=(label) {
            @for (link, x, y) in &placed {
                path class=(link.link) d={ "M" (whole(CX)) " " (whole(CY)) "L" (whole(*x)) " " (whole(*y)) } {}
                text class=(if link.state == "up" { "ll" } else { "ll split" })
                    x=(whole(f64::midpoint(CX, *x) + 20.0)) y=(whole(f64::midpoint(CY, *y) - 10.0))
                    text-anchor="middle" { (link.label) }
            }
            (node(CX, CY, "ring me", if healthy { "up" } else { "degraded" }, self_name, true))
            @for (link, x, y) in &placed { (node(*x, *y, "ring", link.state, &link.name, false)) }
        }
    }
}

/// Each shared service from each place: this node, then every peer that
/// reported on at least one of them. Disagreements first.
fn matrix(summary: &Summary) -> (Vec<String>, Vec<MatrixRow>, usize) {
    let mut peers: Vec<String> = Vec::new();
    for monitor in &summary.monitors {
        for vantage in &monitor.vantages {
            if !peers.contains(&vantage.peer) {
                peers.push(vantage.peer.clone());
            }
        }
    }
    let mut rows: Vec<MatrixRow> = summary
        .monitors
        .iter()
        .filter(|monitor| !monitor.vantages.is_empty())
        .map(|monitor| {
            let here = DisplayState::from(monitor.status);
            let here_cell = match here {
                DisplayState::Up | DisplayState::Degraded => monitor
                    .p50_ms
                    .or(monitor.last_latency_ms)
                    .map_or_else(|| here.word().to_owned(), ms),
                DisplayState::Down => "Down here".to_owned(),
                DisplayState::Maint | DisplayState::None => here.word().to_owned(),
            };
            // What each peer that watches it sees; `None` where one does not.
            let mut seen: Vec<DisplayState> = Vec::new();
            let mut cells = vec![(here.class(), here_cell)];
            for peer in &peers {
                cells.push(
                    match monitor
                        .vantages
                        .iter()
                        .find(|vantage| &vantage.peer == peer)
                    {
                        Some(vantage) => {
                            let state = DisplayState::from(vantage.status);
                            let text = match vantage.p50_ms {
                                Some(latency) if state.answers() => ms(latency),
                                _ => state.word().to_owned(),
                            };
                            seen.push(state);
                            (state.class(), text)
                        }
                        None => (DisplayState::None.class(), "Not watched there".to_owned()),
                    },
                );
            }
            // A peer without data takes no side.
            let disagree = seen
                .iter()
                .filter(|state| **state != DisplayState::None)
                .any(|state| (*state == DisplayState::Down) != (here == DisplayState::Down));
            MatrixRow {
                name: monitor.name.clone(),
                disagree,
                cells,
            }
        })
        .collect();
    rows.sort_by_key(|row| !row.disagree);
    let more = rows.len().saturating_sub(MATRIX_ROWS);
    rows.truncate(MATRIX_ROWS);
    let mut columns = vec!["Here".to_owned()];
    columns.extend(peers);
    (columns, rows, more)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ages_read_at_a_human_size() {
        assert_eq!(ago(21), "21 s");
        assert_eq!(ago(360), "6 min");
        assert_eq!(ago(7200), "2 h");
        assert_eq!(ago(3 * 86_400), "3 d");
    }

    fn link(state: &'static str, word: &'static str) -> PeerLink {
        PeerLink {
            name: "Peer".to_owned(),
            id: "peer".to_owned(),
            state,
            word,
            detail: String::new(),
            label: String::new(),
            link: "link",
        }
    }

    /// Eight peers on the arc made for four drew their owls over each other.
    #[test]
    fn nodes_of_the_map_never_overlap() {
        for count in 2..=12 {
            let links: Vec<PeerLink> = (0..count).map(|_| link("up", "Well")).collect();
            let svg = map("me", true, &links).into_string();
            let mut at: Vec<f64> = svg
                .split("translate(")
                .skip(2) // before the first, then this node itself
                .filter_map(|rest| rest.split(')').next()?.split(' ').nth(1)?.parse().ok())
                .collect();
            at.sort_by(f64::total_cmp);
            assert_eq!(at.len(), count, "{svg}");
            assert!(
                at.windows(2).all(|pair| pair[1] - pair[0] >= 98.0),
                "{at:?}"
            );
            let view: Vec<f64> = svg
                .split("viewBox=\"")
                .nth(1)
                .and_then(|rest| rest.split('"').next())
                .map(|view| view.split(' ').filter_map(|n| n.parse().ok()).collect())
                .expect("a viewBox");
            assert!(at[0] - 34.0 >= view[1] && at[count - 1] + 56.0 <= view[1] + view[3]);
        }
    }

    #[test]
    fn the_map_says_who_was_never_heard() {
        let said = |links: &[PeerLink]| map("me", true, links).into_string();
        let svg = said(&[link("up", "Well"), link("none", "Not heard yet")]);
        assert!(svg.contains("1 never heard from yet."), "{svg}");
        let svg = said(&[link("up", "Well"), link("none", "Not watched")]);
        assert!(
            svg.contains("heartbeats flow on every watched link."),
            "{svg}"
        );
    }
}
