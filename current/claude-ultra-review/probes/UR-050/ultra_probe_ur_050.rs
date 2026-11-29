//! UR-050 probe: one daemon turn requests more evictions than the eviction
//! channel holds.
//!
//! `daemon::run` creates the eviction channel with `mpsc::channel(256)`
//! (daemon.rs:212). `Server::request_eviction` sets the session to Fencing and
//! calls `try_send`; on `Err` it sets `fatal_error` (server.rs:943-956).
//! `Daemon::check_blocklists` (daemon.rs:1120-1130) and D6 `active_timers`
//! (server/runtime/d6.rs:396-428) call `request_eviction` once per matching
//! session in one synchronous pass. The daemon loop drains the channel only in
//! later `select!` turns (daemon.rs:311), and it fail-stops when
//! `check_failure` returns `Err` (daemon.rs:331-335).
//!
//! The probe uses the offline daemon fixture of `daemon::tests`. It replaces
//! the fixture's 8-slot eviction channel with the production capacity and
//! opens N sessions from one host. Then it runs one daemon turn of each
//! trigger: an OSDMap with one CIDR range entry (`MapApplied`), or one tick
//! after all sessions passed `session_autoclose`.
use super::*;
use crate::session::SessionState;

/// The capacity that `daemon::run` gives the eviction channel (daemon.rs:212).
const PRODUCTION_EVICT_CAPACITY: usize = 256;
const BLOCKLIST_EPOCH: u32 = 7;

/// A client link with a chosen peer address. Each session is one client
/// instance on host 10.1.0.5 with its own nonce, as separate ceph-fuse or
/// libcephfs processes, or kernel mounts with distinct client instances, have.
#[derive(Clone)]
struct HostLink {
    inner: Link,
    addr: denc::EntityAddr,
}

impl ClientLink for HostLink {
    fn authenticated_identity(&self) -> Option<(String, denc::Bytes)> {
        self.inner.authenticated_identity()
    }
    fn send_raw(&self, raw: denc::RawMessage) -> bool {
        self.inner.send_raw(raw)
    }
    fn features(&self) -> u64 {
        self.inner.features()
    }
    fn peer_addr(&self) -> denc::EntityAddr {
        self.addr
    }
}

#[derive(Debug)]
struct Burst {
    sessions: usize,
    applied: std::result::Result<(), String>,
    server_fatal: Option<String>,
    check_failure: Option<String>,
    fencing: usize,
    still_open: usize,
    queued: usize,
    fences: usize,
}

fn client_addr(client: u64) -> denc::EntityAddr {
    denc::EntityAddr::new(
        denc::AddrType::LEGACY,
        "10.1.0.5:0".parse().unwrap(),
        u32::try_from(client).unwrap(),
    )
}

/// The offline daemon with the production eviction channel and `clients`
/// Open sessions from host 10.1.0.5.
async fn daemon_with_sessions(clients: u64) -> (Daemon, mpsc::Receiver<Eviction>) {
    let (mut d, _fixture_evictions, _) = offline_daemon().await;
    let (evict_tx, evict_rx) = mpsc::channel(PRODUCTION_EVICT_CAPACITY);
    d.evict_tx = evict_tx.clone();
    d.server.as_mut().unwrap().set_evict_channel(evict_tx);
    let open =
        proto::MClientSession::new(proto::SessionOp::REQUEST_OPEN, 0).to_raw(denc::features::ALL);
    for client in 1..=clients {
        let link = HostLink {
            inner: Link::default(),
            addr: client_addr(client),
        };
        dispatch_client_raw(
            d.server.as_mut().unwrap(),
            &mut d.sessions,
            client,
            Box::new(link),
            vec![],
            open.clone(),
        );
        settle(&mut d).await;
    }
    assert_eq!(
        d.sessions.len() as u64,
        clients,
        "precondition: every OPEN succeeds"
    );
    assert_eq!(
        count(&d, SessionState::Open) as u64,
        clients,
        "precondition: every session is Open before the trigger"
    );
    assert!(d.check_failure().is_ok(), "precondition: no fail-stop");
    (d, evict_rx)
}

fn count(d: &Daemon, state: SessionState) -> usize {
    d.sessions
        .clients()
        .iter()
        .filter(|c| d.sessions.get(**c).is_some_and(|s| s.state == state))
        .count()
}

/// Record the turn's outcome, then drain the channel as later turns do:
/// `Some(request) = evict_rx.recv() => d.queue_eviction(request)?`.
fn outcome(
    mut d: Daemon,
    mut evict_rx: mpsc::Receiver<Eviction>,
    applied: std::result::Result<(), String>,
) -> Burst {
    let server_fatal = d.server.as_ref().unwrap().fatal_error().map(str::to_owned);
    let check_failure = d.check_failure().err().map(|e| e.to_string());
    let fencing = count(&d, SessionState::Fencing);
    let still_open = count(&d, SessionState::Open);
    let sessions = d.sessions.len();
    let mut queued = 0;
    while let Ok(request) = evict_rx.try_recv() {
        queued += 1;
        d.queue_eviction(request).unwrap();
    }
    let fences = d.fences.len();
    stop_offline(&d);
    Burst {
        sessions,
        applied,
        server_fatal,
        check_failure,
        fencing,
        still_open,
        queued,
        fences,
    }
}

/// One `select!` turn after `ceph osd blocklist range add 10.1.0.0/16`:
/// `obj_events.recv() => d.on_objecter_event(ev)?`, then `d.check_failure()`.
async fn blocklist_burst(clients: u64) -> Burst {
    let (mut d, evict_rx) = daemon_with_sessions(clients).await;
    let mut map = osdc::OsdMap::empty();
    map.epoch = BLOCKLIST_EPOCH;
    // A range entry: the nonce is the prefix length.
    map.range_blocklist.insert(
        denc::EntityAddr::new(denc::AddrType::LEGACY, "10.1.0.0:0".parse().unwrap(), 16),
        denc::UTime::default(),
    );
    assert!((1..=clients).all(|c| map.is_blocklisted(&client_addr(c))));
    assert!(
        !d.msgr.my_addrs().0.iter().any(|a| map.is_blocklisted(a)),
        "precondition: the MDS messenger address (127.0.0.1) is not in the range"
    );
    d.objecter.install_map(map);
    d.objecter
        .wait_for_map_timeout(BLOCKLIST_EPOCH, Duration::from_secs(1))
        .await
        .unwrap();
    let applied = d
        .on_objecter_event(ObjecterEvent::MapApplied {
            epoch: BLOCKLIST_EPOCH,
        })
        .map_err(|e| e.to_string());
    outcome(d, evict_rx, applied)
}

/// Control: a burst that fits the 256-slot channel fences every session.
#[tokio::test]
async fn ur_050_control_256_blocklisted_sessions_fit_the_channel() {
    let burst = blocklist_burst(256).await;
    eprintln!("UR-050 control, blocklist (256 sessions): {burst:#?}");
    assert_eq!(burst.sessions, 256);
    assert_eq!(burst.applied, Ok(()));
    assert_eq!(burst.server_fatal, None);
    assert_eq!(burst.check_failure, None);
    assert_eq!(burst.fencing, 256);
    assert_eq!(burst.still_open, 0);
    assert_eq!(burst.queued, 256);
    assert_eq!(burst.fences, 256);
}

/// Probe: one range entry covers 300 sessions. Correct behaviour, as in C++
/// Server::apply_blocklist: the rank keeps serving and every blocklisted
/// session stops admission. MAX_FENCES (1,024, daemon.rs:38) admits 300.
#[tokio::test]
async fn ur_050_range_blocklist_of_300_sessions_fences_all_without_fail_stop() {
    let burst = blocklist_burst(300).await;
    eprintln!("UR-050 probe, blocklist (300 sessions): {burst:#?}");
    assert_eq!(burst.sessions, 300);
    assert_eq!(burst.applied, Ok(()));
    assert_eq!(
        burst.server_fatal, None,
        "UR-050: the blocklist burst set Server::fatal_error (rank fail-stop)"
    );
    assert_eq!(
        burst.check_failure, None,
        "UR-050: Daemon::check_failure returns Err, so daemon::run exits"
    );
    assert_eq!(
        burst.fencing, 300,
        "every blocklisted session must be Fencing"
    );
    assert_eq!(burst.still_open, 0, "no blocklisted session may stay Open");
}

/// Probe, second trigger: 300 sessions passed `session_autoclose` (300 s
/// default, server.rs:746) before one tick. The 1 s tick arm runs
/// `Daemon::on_tick`, which calls `Server::tick_serving(.., true)`
/// (daemon.rs:1718-1719). That runs D6 `active_timers`
/// (server/runtime.rs:2162-2163). Correct behaviour: no fail-stop. A fix may
/// defer evictions past the channel capacity to a later tick.
#[tokio::test]
async fn ur_050_autoclose_of_300_sessions_in_one_tick_does_not_fail_stop() {
    let (mut d, evict_rx) = daemon_with_sessions(300).await;
    let idle_since = Instant::now()
        .checked_sub(Duration::from_secs(301))
        .expect("the monotonic clock is older than 301 s");
    for s in d.sessions.iter_mut() {
        s.last_renew = idle_since;
    }
    assert!(
        d.is_serving(),
        "precondition: on_tick takes the serving branch"
    );
    // One `select!` turn: `_ = tick.tick() => d.on_tick()`, then `d.check_failure()`.
    d.on_tick();
    let burst = outcome(d, evict_rx, Ok(()));
    eprintln!("UR-050 probe, autoclose (300 sessions): {burst:#?}");
    assert_eq!(burst.sessions, 300);
    assert_eq!(
        burst.server_fatal, None,
        "UR-050: the autoclose burst set Server::fatal_error (rank fail-stop)"
    );
    assert_eq!(
        burst.check_failure, None,
        "UR-050: Daemon::check_failure returns Err, so daemon::run exits"
    );
}
