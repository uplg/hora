use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use super::*;

/// What the pretended references do, and how often they were asked.
#[derive(Default)]
struct References {
    answer: AtomicBool,
    asked: AtomicU32,
}

const LAN: &str = "192.168.1.5";
const TIMEOUT: Option<FailureKind> = Some(FailureKind::Timeout);

fn config(extra: &str) -> Arc<Config> {
    let monitor = |id: &str, target: &str| {
        format!(
            "[[monitors]]\nid = \"{id}\"\nname = \"{id}\"\nkind = \"tcp\"\n\
             target = \"{target}:443\"\ninterval_secs = 60\n"
        )
    };
    Arc::new(
        crate::config::parse(&format!(
            "[page]\n[server]\n{extra}\n{}{}{}[[monitors]]\nid = \"job\"\nname = \"job\"\n\
             kind = \"push\"\nallow_unauthenticated = true\ninterval_secs = 600\n",
            monitor("web", "203.0.113.7"),
            monitor("lan", LAN),
            monitor("own", "127.0.0.1"),
        ))
        .expect("config"),
    )
}

/// A node whose references answer as `references` says.
fn node(
    config: Arc<Config>,
    store: &Store,
) -> (
    Arc<Connectivity>,
    Arc<References>,
    watch::Sender<Arc<Config>>,
) {
    let references = Arc::new(References::default());
    let (tx, rx) = watch::channel(config);
    let asked = Arc::clone(&references);
    let connectivity = Connectivity::with(
        rx,
        store.clone(),
        Box::new(move |_| {
            asked.asked.fetch_add(1, Ordering::SeqCst);
            Box::pin(std::future::ready(asked.answer.load(Ordering::SeqCst)))
        }),
    );
    (connectivity, references, tx)
}

/// Past every "asked a moment ago".
fn later(node: &Connectivity) {
    node.state().asked = None;
}

async fn excused(node: &Connectivity, id: &str, reason: Option<FailureKind>) -> bool {
    let monitor = node.config.borrow().find_monitor(id).unwrap().clone();
    node.excuses(&monitor, reason, Instant::now()).await
}

#[tokio::test]
async fn an_offline_host_blames_no_target_on_the_internet() {
    let store = Store::in_memory().await;
    let (node, references, _tx) = node(config(""), &store);
    references.answer.store(true, Ordering::SeqCst);
    assert!(!node.is_offline().await);
    // Online: a dead target is a dead target.
    assert!(!excused(&node, "web", TIMEOUT).await);

    references.answer.store(false, Ordering::SeqCst);
    later(&node);
    assert!(excused(&node, "web", TIMEOUT).await);
    assert!(node.offline_since().is_some());
    // What answered, or was not a check of the network, still counts.
    for reason in [FailureKind::Http, FailureKind::Content, FailureKind::Plugin] {
        assert!(!excused(&node, "web", Some(reason)).await, "{reason:?}");
    }
    assert!(!excused(&node, "web", None).await);
    // The host itself is reachable whatever the network does.
    assert!(!excused(&node, "own", TIMEOUT).await);

    // Back: the check that was waiting meanwhile is excused, the next not.
    let monitor = node.config.borrow().find_monitor("web").unwrap().clone();
    let began = Instant::now();
    references.answer.store(true, Ordering::SeqCst);
    later(&node);
    assert!(node.excuses(&monitor, TIMEOUT, began).await);
    assert_eq!(node.offline_since(), None);
    later(&node);
    assert!(!excused(&node, "web", TIMEOUT).await);
}

/// A node kept off the internet never hears from the references: nothing
/// changes for it, whatever fails.
#[tokio::test]
async fn references_that_never_answered_excuse_nothing() {
    let store = Store::in_memory().await;
    let (node, _references, _tx) = node(config(""), &store);
    for _ in 0..3 {
        assert!(!excused(&node, "web", TIMEOUT).await);
        later(&node);
    }
    assert_eq!(node.offline_since(), None);
}

#[tokio::test]
async fn switched_off_it_asks_nobody() {
    let store = Store::in_memory().await;
    let (node, references, _tx) = node(config("[connectivity]\ncheck = false"), &store);
    assert!(!excused(&node, "web", TIMEOUT).await);
    assert!(!node.is_offline().await);
    assert_eq!(node.hold(None, 0, 60, 0).await, None);
    let monitor = node.config.borrow().find_monitor("web").unwrap().clone();
    node.reached(&monitor, Instant::now()).await;
    assert_eq!(references.asked.load(Ordering::SeqCst), 0);
}

/// Started without network, a node that had some before knows it is the one
/// that is offline; with other references it has to hear from them first.
#[tokio::test]
async fn that_the_references_answered_outlives_a_restart() {
    let store = Store::in_memory().await;
    let (before, references, _tx) = node(config(""), &store);
    references.answer.store(true, Ordering::SeqCst);
    assert!(!before.is_offline().await);

    let (after, _references, _tx) = node(config(""), &store);
    assert!(excused(&after, "web", TIMEOUT).await);
    let others = config("[connectivity]\ntargets = [\"192.0.2.1:443\"]");
    let (other, _references, _tx) = node(others, &store);
    assert!(!excused(&other, "web", TIMEOUT).await);
}

/// A firewall that begins to block the references must not hide outages.
#[tokio::test]
async fn a_target_that_answers_contradicts_silent_references() {
    let store = Store::in_memory().await;
    let (node, references, _tx) = node(config(""), &store);
    references.answer.store(true, Ordering::SeqCst);
    node.is_offline().await;
    references.answer.store(false, Ordering::SeqCst);
    later(&node);
    let before = Instant::now();
    later(&node);
    assert!(excused(&node, "web", TIMEOUT).await);

    let monitor = |id: &str| node.config.borrow().find_monitor(id).unwrap().clone();
    // A check begun while there was still a network proves nothing, nor does
    // one of an internal target.
    node.reached(&monitor("web"), before).await;
    later(&node);
    node.reached(&monitor("lan"), Instant::now()).await;
    assert!(node.offline_since().is_some());

    node.reached(&monitor("web"), Instant::now()).await;
    assert_eq!(node.offline_since(), None);
    later(&node);
    assert!(!excused(&node, "web", TIMEOUT).await);
    // Not after a restart either, until they answer again.
    assert_eq!(db::meta_get(&store, REACHED_KEY).await.unwrap(), None);
    references.answer.store(true, Ordering::SeqCst);
    later(&node);
    node.is_offline().await;
    references.answer.store(false, Ordering::SeqCst);
    later(&node);
    assert!(excused(&node, "web", TIMEOUT).await);
}

/// A whole fleet failing at once asks once.
#[tokio::test]
async fn checks_failing_together_share_one_question() {
    let store = Store::in_memory().await;
    let (node, references, _tx) = node(config(""), &store);
    references.answer.store(true, Ordering::SeqCst);
    node.is_offline().await;
    futures_util::future::join_all((0..50).map(|_| excused(&node, "web", TIMEOUT))).await;
    assert_eq!(references.asked.load(Ordering::SeqCst), 1);
}

/// A heartbeat that could not come in is waited for; one missed well before
/// the network went is missed.
#[tokio::test]
async fn a_heartbeat_due_while_offline_is_waited_for() {
    let store = Store::in_memory().await;
    let (node, references, _tx) = node(config(""), &store);
    let now = jiff::Timestamp::now().as_second();
    references.answer.store(true, Ordering::SeqCst);
    assert_eq!(node.hold(None, now, 600, now).await, None);

    references.answer.store(false, Ordering::SeqCst);
    later(&node);
    // Offline is only found out by this look, after the deadline.
    assert!(node.hold(None, now - 60, 600, now).await.is_some());
    assert_eq!(node.hold(None, now - 3600, 600, now).await, None);

    references.answer.store(true, Ordering::SeqCst);
    later(&node);
    node.is_offline().await;
    let until = node
        .hold(None, now, 600, now)
        .await
        .expect("one more interval");
    assert!((now + 600..=now + 605).contains(&until));
    assert_eq!(node.hold(None, now, 600, until + 1).await, None);
}

/// Through the monitor's own judgement: no miss recorded, no outcome.
#[tokio::test]
async fn an_offline_host_records_no_missed_heartbeat() {
    use crate::heartbeat::{Cadence, heartbeat_evaluation_for};
    let store = Store::in_memory().await;
    let (node, references, _tx) = node(config(""), &store);
    references.answer.store(true, Ordering::SeqCst);
    node.is_offline().await;
    let now = jiff::Timestamp::now().as_second();
    let look = async || {
        let every = Cadence::Every(600);
        let excuse = Some((&*node, 600));
        heartbeat_evaluation_for(&store, "job", &every, now - 601, None, excuse, 0, now)
            .await
            .expect("readable")
    };
    references.answer.store(false, Ordering::SeqCst);
    later(&node);
    assert!(look().await.outcome.is_none());
    assert_eq!(db::last_check_time(&store, "job").await.unwrap(), None);
    // Without an excuse it is what it always was.
    node.state().offline = None;
    references.answer.store(true, Ordering::SeqCst);
    later(&node);
    assert!(look().await.outcome.is_some_and(|outcome| !outcome.is_up()));
}

/// Told once, when the spell is over and a channel takes it.
#[tokio::test]
async fn a_spell_is_told_once_it_is_over() {
    let store = Store::in_memory().await;
    let (node, _references, _tx) = node(config(""), &store);
    let client = crate::http::client(None).unwrap();
    // No channel: nobody to wait for.
    let notifier = crate::notifications::shared(&node.config.borrow(), &client);
    let now = jiff::Timestamp::now().as_second();
    node.state().untold = vec![(now - 2100, now)];
    assert!(node.tell(&notifier).await);
    assert_eq!(node.state().untold, [] as [(i64, i64); 0]);
    assert_eq!(
        spells(&[(0, 2100)]),
        "No network from 1970-01-01 00:00:00 UTC to 1970-01-01 00:35:00 UTC (35 min). Checks of \
         what is on the internet were skipped meanwhile, not counted as failures."
    );
}

#[tokio::test]
async fn a_reference_answers_even_by_refusing() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let open = listener.local_addr().unwrap().to_string();
    assert!(any_answers(vec![open.clone()]).await);
    drop(listener);
    assert!(any_answers(vec![open]).await);
    assert!(!any_answers(vec!["nothing".to_owned()]).await);
}

#[tokio::test]
async fn a_target_is_placed_by_its_address() {
    for (host, inside) in [
        ("192.168.1.5", true),
        ("127.0.0.1", true),
        ("fd00::1", true),
        ("[fd00::1]", true),
        ("localhost", true),
        ("203.0.113.7", false),
        ("2001:db8::1", false),
    ] {
        let place = reach(host).await;
        assert_eq!(matches!(place, Reach::Internal(_)), inside, "{host}");
    }
    assert!(!no_route("127.0.0.1".parse().unwrap()));
}

#[test]
fn the_references_are_validated() {
    let load = |section: &str| {
        crate::config::parse(&format!("[page]\n[server]\n[connectivity]\n{section}\n"))
            .map(|config| config.connectivity)
    };
    let default = load("").unwrap();
    assert!(default.check && default.targets.len() == 4);
    assert!(load("targets = [\"192.168.1.1:80\", \"[fd00::1]:53\", \"box.lan:443\"]").is_ok());
    assert!(!load("check = false\ntargets = []").unwrap().check);
    for bad in [
        "targets = []",
        "targets = [\"1.1.1.1\"]",
        "targets = [\"1.1.1.1:0\"]",
        "targets = [\"a b:443\"]",
        "target = [\"1.1.1.1:443\"]",
    ] {
        assert!(load(bad).is_err(), "{bad}");
    }
}

/// Asking references that never answered cannot change the verdict: the failed
/// check, and the peer that waits for it, are not made to wait.
#[tokio::test]
async fn references_that_never_answered_are_not_waited_for() {
    let store = Store::in_memory().await;
    let (node, references, _tx) = node(config(""), &store);
    assert!(!excused(&node, "web", TIMEOUT).await);
    assert_eq!(references.asked.load(Ordering::SeqCst), 0);
}

/// Another list of references during a spell does not end it: only an answer
/// does, from the new ones or from those it began on.
#[tokio::test]
async fn a_changed_list_does_not_end_a_spell() {
    let store = Store::in_memory().await;
    let (node, references, tx) = node(config(""), &store);
    references.answer.store(true, Ordering::SeqCst);
    assert!(!node.is_offline().await);
    references.answer.store(false, Ordering::SeqCst);
    later(&node);
    assert!(node.is_offline().await);
    let since = node.offline_since();

    tx.send_replace(config("[connectivity]\ntargets = [\"192.0.2.1:443\"]"));
    later(&node);
    assert!(excused(&node, "web", TIMEOUT).await);
    assert_eq!(node.offline_since(), since);
    references.answer.store(true, Ordering::SeqCst);
    later(&node);
    assert!(!node.is_offline().await);
    assert!(
        node.state().last.is_some(),
        "a spell that ended, told as such"
    );
}

/// A job that got through during the spell does not need the internet to: when
/// it stops, it is missed.
#[tokio::test]
async fn a_heartbeat_that_comes_in_while_offline_is_not_excused_later() {
    let store = Store::in_memory().await;
    let (node, references, _tx) = node(config(""), &store);
    references.answer.store(true, Ordering::SeqCst);
    assert!(!node.is_offline().await);
    references.answer.store(false, Ordering::SeqCst);
    later(&node);
    assert!(node.is_offline().await);
    let since = node.offline_since().expect("offline");
    let late = since + 100;
    assert!(node.hold(Some(since - 5), late, 60, late).await.is_some());
    assert_eq!(node.hold(Some(since + 30), late, 60, late).await, None);
}
