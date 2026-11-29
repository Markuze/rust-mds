//! UR-031 probe. Each new session OPEN allocates one lifetime incarnation in
//! `rmds.sessions.0`. Closed rows are never retired, and the repository bound is
//! `SESSION_LIMIT` = 4,096 allocations. The correct result for the 4,097th
//! allocation is an MClientSession REJECT (or OPEN) for that one client while
//! the rank keeps serving its existing sessions. A successor must not repeat a
//! fail-stop. This probe drives the production `Server`, the real store worker
//! and the in-memory RADOS oracle. It needs no cluster.
use super::*;
use crate::{
    session::SessionMap,
    test_backend::{Fence, MemoryBackend},
    test_runtime::{Peer, send},
};
use denc::Message;
use proto::{MClientSession, SessionOp};

/// Production defaults except `rmds_max_checkpoint_generations`. One open and
/// close cycle writes one CloseSession WAL record. 4,096 records need 256
/// checkpoints at the default `rmds_checkpoint_records = 16`. The default budget
/// of 64 generations stops the loop first (UR-068; see the control test). The
/// checkpoint-capacity warning tells the operator to raise that key.
/// `SESSION_LIMIT` has no key.
fn limits() -> Limits {
    Limits {
        max_checkpoint_generations: 1024,
        ..Limits::default()
    }
}

fn describe(kind: &EventKind) -> String {
    match kind {
        EventKind::Loaded(_) => "Loaded".into(),
        EventKind::Committed(seq) => format!("Committed({seq})"),
        EventKind::InitialTrimmed(seq) => format!("InitialTrimmed({seq})"),
        EventKind::Opened(row) => format!("Opened({:?})", row.key),
        EventKind::Closing(key) => format!("Closing({key:?})"),
        EventKind::Closed { key, cleanup_seq } => format!("Closed({key:?}, {cleanup_seq})"),
        EventKind::Checkpoint(d) => format!("Checkpoint(generation {})", d.generation),
        EventKind::Capacity(reason) => format!("Capacity({reason:?})"),
        EventKind::Failed(error) => format!("Failed({error})"),
    }
}

async fn next(rx: &mut mpsc::Receiver<Event>) -> Event {
    tokio::time::timeout(Duration::from_secs(10), rx.recv())
        .await
        .expect("store worker event timeout")
        .expect("store worker stopped")
}

fn session_ops(peer: &Peer) -> Vec<SessionOp> {
    peer.output
        .lock()
        .unwrap()
        .iter()
        .filter(|raw| raw.msg_type == proto::msg_type::CLIENT_SESSION)
        .map(|raw| MClientSession::from_raw(raw.clone()).unwrap().op)
        .collect()
}

fn has_reply(peer: &Peer, tid: u64) -> bool {
    peer.output.lock().unwrap().iter().any(|raw| {
        raw.msg_type == proto::msg_type::CLIENT_REPLY
            && proto::MClientReply::from_raw(raw.clone()).unwrap().tid == tid
    })
}

/// Store facts read straight from the in-memory rank-session object.
fn store_facts(backend: &MemoryBackend) -> (String, usize) {
    let memory = backend.memory.lock().unwrap();
    let object = &memory.objects["rmds.sessions.0"];
    let counter = String::from_utf8(object.attrs["rmds.next_incarnation"].to_vec()).unwrap();
    let rows = object
        .values
        .keys()
        .filter(|k| k.starts_with(b"s/"))
        .count();
    (counter, rows)
}

/// Checkpoint generations written (state + manifest objects / 2).
fn checkpoints(backend: &MemoryBackend) -> usize {
    let memory = backend.memory.lock().unwrap();
    memory
        .objects
        .keys()
        .filter(|k| k.starts_with("rmds.checkpoint.0."))
        .count()
        / 2
}

/// The frozen root-only bootstrap, as `persistence::tests::seed_only` runs it.
async fn seed(backend: &MemoryBackend, limits: &Limits) {
    let (mut start, gate, _authority) = super::tests::start(1, true);
    start.limits = limits.clone();
    let (_tx, commands) = mpsc::channel(16);
    let (events, mut rx) = mpsc::channel(1);
    worker(
        backend.clone(),
        start,
        gate,
        Fence::new(backend.clone()),
        commands,
        events,
    )
    .await;
    let event = rx.recv().await.unwrap();
    assert!(matches!(
        event.kind,
        EventKind::Failed(StoreError::UpgradeRequired)
    ));
}

/// Attribution control. Call the production repository directly on the real
/// post-failure store with a chosen `max_records`. Returns the counter and the
/// result for one new client.
async fn direct_open(
    backend: MemoryBackend,
    max_records: usize,
) -> (u64, Result<(SessionKey, u64), StoreError>) {
    let identity = super::tests::start(1, true).0.identity;
    let mut repository = SessionRepository::new(backend, identity, 0, max_records).unwrap();
    let control = repository.inspect_sessions().await.unwrap();
    let (counter, revision) = (control.next_incarnation, control.revision);
    let record = NewSessionRecord {
        client: 30_003,
        open_id: [9; 16],
        authenticated_entity: "client.test".into(),
        authorization_context: Bytes::new(),
        peer_addresses: denc::EntityAddrVec(vec![Peer::new(30_003).addr]),
        client_features: 0,
        server_features: proto::features::MDS_SUPPORTED_FEATURES,
        metadata: Default::default(),
    };
    let result = repository
        .open_session_record(&AcquiredSessions { control }, revision, record)
        .await;
    (counter, result)
}

struct Rank {
    server: crate::server::Server,
    sessions: SessionMap,
    rx: mpsc::Receiver<Event>,
    task: tokio::task::JoinHandle<()>,
    _authority: watch::Sender<Authority>,
    loaded_rows: usize,
    loaded_closed: usize,
}

impl Rank {
    async fn load(backend: &MemoryBackend, incarnation: u64, limits: &Limits) -> Self {
        let (mut start, gate, authority) = super::tests::start(incarnation, false);
        start.limits = limits.clone();
        let (tx, commands) = mpsc::channel(16);
        let (events, mut rx) = mpsc::channel(64);
        let task = tokio::spawn(worker(
            backend.clone(),
            start,
            gate,
            Fence::new(backend.clone()),
            commands,
            events,
        ));
        let event = next(&mut rx).await;
        let EventKind::Loaded(loaded) = event.kind else {
            panic!("rank {incarnation} did not load: {}", describe(&event.kind));
        };
        let loaded_rows = loaded.sessions.records.len();
        let loaded_closed = loaded
            .sessions
            .records
            .iter()
            .filter(|r| r.lifecycle == SessionLifecycle::Closed)
            .count();
        let server = crate::server::Server::from_loaded(
            "a".into(),
            1,
            1,
            *loaded,
            EngineConfig::default(),
            limits,
            tx,
            1,
            16,
            Duration::from_secs(30),
        )
        .unwrap();
        Self {
            server,
            sessions: SessionMap::default(),
            rx,
            task,
            _authority: authority,
            loaded_rows,
            loaded_closed,
        }
    }

    /// Pump and apply real worker events until idle. Any fatal error panics.
    async fn settle(&mut self, context: &str) {
        for _ in 0..4096 {
            self.server.pump(&mut self.sessions, 32);
            if self.server.pending_storage() > 0 {
                let event = next(&mut self.rx).await;
                let kind = describe(&event.kind);
                self.server.on_storage_event(
                    &mut self.sessions,
                    event.owner.unwrap(),
                    event.operation,
                    event.kind,
                );
                assert!(
                    self.server.fatal_error().is_none(),
                    "{context}: rank failed after {kind}: {:?}",
                    self.server.fatal_error()
                );
            } else if !self.server.has_work() {
                return;
            }
        }
        panic!("{context}: rank did not settle");
    }

    /// Mirrors the daemon phase order. After structural completion (REJOIN),
    /// `Daemon::refresh_authority` allows finalization (daemon.rs:435-441).
    async fn recover(&mut self) {
        for round in 0..16 {
            self.settle(&format!("recovery round {round}")).await;
            if self.server.try_finish_recovery(&mut self.sessions) {
                self.server.pause_data_work(false);
                return;
            }
            if self.server.recovery_structural_done() {
                self.server.allow_recovery_finalization(true);
            }
        }
        panic!(
            "recovery did not finish: gather={}, structural_done={}, loaded={}, recovered={}, sessions={}",
            self.server.gather_len(),
            self.server.recovery_structural_done(),
            self.server.recovery_loaded(),
            self.server.recovered(),
            self.sessions.len()
        );
    }

    async fn open(&mut self, client: u64, peer: &Peer) {
        send(
            &mut self.server,
            &mut self.sessions,
            client,
            peer,
            MClientSession::new(SessionOp::REQUEST_OPEN, 0),
        );
        self.settle(&format!("OPEN client {client}")).await;
        assert!(
            session_ops(peer).contains(&SessionOp::OPEN),
            "client {client}: no OPEN reply"
        );
        peer.clear();
    }

    async fn close(&mut self, client: u64, peer: &Peer) {
        let seq = self.sessions.get(client).unwrap().push_seq();
        send(
            &mut self.server,
            &mut self.sessions,
            client,
            peer,
            MClientSession::new(SessionOp::REQUEST_CLOSE, seq),
        );
        self.settle(&format!("CLOSE client {client}")).await;
        assert!(self.sessions.get(client).is_none(), "client {client} open");
        assert!(
            session_ops(peer).contains(&SessionOp::CLOSE),
            "client {client}: no CLOSE reply"
        );
        peer.clear();
    }

    /// REQUEST_CLOSE without asserting. True when CLOSE arrives and the session is gone.
    async fn try_close(&mut self, client: u64, peer: &Peer) -> bool {
        let seq = self.sessions.get(client).unwrap().push_seq();
        send(
            &mut self.server,
            &mut self.sessions,
            client,
            peer,
            MClientSession::new(SessionOp::REQUEST_CLOSE, seq),
        );
        for _ in 0..64 {
            self.server.pump(&mut self.sessions, 32);
            if self.server.fatal_error().is_some() {
                break;
            }
            if self.server.pending_storage() > 0 {
                let event = next(&mut self.rx).await;
                self.server.on_storage_event(
                    &mut self.sessions,
                    event.owner.unwrap(),
                    event.operation,
                    event.kind,
                );
            } else if !self.server.has_work() {
                break;
            }
        }
        self.sessions.get(client).is_none() && session_ops(peer).contains(&SessionOp::CLOSE)
    }

    /// Send one new REQUEST_OPEN and drive the real worker without asserting.
    async fn observe_new_open(&mut self, client: u64, peer: &Peer) -> Observation {
        send(
            &mut self.server,
            &mut self.sessions,
            client,
            peer,
            MClientSession::new(SessionOp::REQUEST_OPEN, 0),
        );
        let mut events = Vec::new();
        for _ in 0..64 {
            self.server.pump(&mut self.sessions, 32);
            if self.server.fatal_error().is_some() {
                break;
            }
            if self.server.pending_storage() > 0 {
                let event = next(&mut self.rx).await;
                events.push(describe(&event.kind));
                self.server.on_storage_event(
                    &mut self.sessions,
                    event.owner.unwrap(),
                    event.operation,
                    event.kind,
                );
            } else if !self.server.has_work() {
                break;
            }
        }
        self.server.pump(&mut self.sessions, 32);
        Observation {
            events,
            fatal: self.server.fatal_error().map(str::to_string),
            replies: session_ops(peer),
        }
    }

    /// One MKDIR from an existing session. True when its CLIENT_REPLY arrives.
    async fn serves(&mut self, client: u64, peer: &Peer, tid: u64, name: &'static str) -> bool {
        peer.clear();
        let mut request = proto::MClientRequest::new(tid, proto::MdsOp::MKDIR);
        request.path = proto::FilePath::new(1, name);
        request.head.flags = proto::request::request_flags::WANT_DENTRY;
        send(&mut self.server, &mut self.sessions, client, peer, request);
        for _ in 0..64 {
            self.server.pump(&mut self.sessions, 32);
            if self.server.fatal_error().is_some() {
                break;
            }
            if self.server.pending_storage() > 0 {
                let event = next(&mut self.rx).await;
                self.server.on_storage_event(
                    &mut self.sessions,
                    event.owner.unwrap(),
                    event.operation,
                    event.kind,
                );
            } else if !self.server.has_work() {
                break;
            }
        }
        has_reply(peer, tid)
    }
}

#[derive(Debug)]
struct Observation {
    events: Vec<String>,
    fatal: Option<String>,
    replies: Vec<SessionOp>,
}
impl Observation {
    fn correct(&self) -> bool {
        self.fatal.is_none()
            && self
                .replies
                .iter()
                .any(|op| *op == SessionOp::REJECT || *op == SessionOp::OPEN)
    }
}

#[tokio::test]
async fn ur031_4097th_lifetime_incarnation_must_not_fail_stop_rank_or_successor() {
    let backend = MemoryBackend::default();
    seed(&backend, &limits()).await;

    // Rank A (gid 2): one long-lived session, then 4,095 open/close cycles.
    // Each cycle is a new mount: a new global_id and a new connection.
    let mut a = Rank::load(&backend, 2, &limits()).await;
    a.recover().await;
    let resident = Peer::new(1);
    a.open(1, &resident).await;
    let started = std::time::Instant::now();
    for i in 1..SESSION_LIMIT as u64 {
        let client = 10_000 + i;
        let peer = Peer::new(client as u32);
        a.open(client, &peer).await;
        a.close(client, &peer).await;
    }
    let cycles = started.elapsed();
    let checkpoints_a = checkpoints(&backend);
    let wal_records_a = String::from_utf8(
        backend.memory.lock().unwrap().objects["rmds.wal.0.0"].attrs["rmds.tail"].to_vec(),
    )
    .unwrap();
    let (counter_a, rows_a) = store_facts(&backend);
    let live_a = a.sessions.len();
    assert_eq!(counter_a, (SESSION_LIMIT + 1).to_string());
    assert_eq!(rows_a, SESSION_LIMIT);
    assert!(a.server.fatal_error().is_none());
    assert!(
        a.serves(1, &resident, 1, "before").await,
        "the resident session must be served before the limit"
    );

    // The 4,097th lifetime allocation: one more new mount on rank A.
    let newcomer_a = Peer::new(30_001);
    let writes_before = backend.memory.lock().unwrap().writes;
    let obs_a = a.observe_new_open(30_001, &newcomer_a).await;
    let writes_after = backend.memory.lock().unwrap().writes;
    let resident_served_a = a.serves(1, &resident, 2, "after").await;
    let (counter_after_a, rows_after_a) = store_facts(&backend);

    // Successor B (gid 3) adopts the same store, as a standby would.
    a.task.abort();
    let _ = (&mut a.task).await;
    drop(a);
    let mut b = Rank::load(&backend, 3, &limits()).await;
    let rows_b = b.loaded_rows;
    let closed_b = b.loaded_closed;
    b.settle("successor startup").await;
    // The daemon confirms the RECONNECT phase, as daemon.rs:685-690 does.
    b.server
        .confirm_reconnect(std::time::Instant::now(), Duration::from_secs(45));
    let reconnect = Peer::new(2);
    send(
        &mut b.server,
        &mut b.sessions,
        1,
        &reconnect,
        proto::MClientReconnect::default(),
    );
    b.recover().await;
    let resident_served_b = b.serves(1, &reconnect, 3, "successor").await;
    let newcomer_b = Peer::new(30_002);
    let obs_b = b.observe_new_open(30_002, &newcomer_b).await;
    let resident_served_after_b = b.serves(1, &reconnect, 4, "successor-after").await;
    b.task.abort();
    let _ = (&mut b.task).await;

    // Attribution: the same store refuses at the production bound and admits
    // one more allocation at bound + 1 (on a private copy). The refusal is the
    // incarnation check at store/src/sessions.rs:381-384, not a WAL or
    // checkpoint bound.
    let (counter_direct, at_limit) = direct_open(backend.clone(), SESSION_LIMIT).await;
    let copy = MemoryBackend::default();
    copy.memory.lock().unwrap().objects = backend.memory.lock().unwrap().objects.clone();
    let (_, above_limit) = direct_open(copy, SESSION_LIMIT + 1).await;
    eprintln!(
        "attribution: writes across the refused OPEN {writes_before}->{writes_after}; \
         direct open_session_record at max_records={SESSION_LIMIT} with \
         next_incarnation={counter_direct}: {at_limit:?}; \
         same state with max_records={}: {above_limit:?}",
        SESSION_LIMIT + 1
    );
    assert_eq!(
        writes_before, writes_after,
        "attribution: the refused OPEN wrote"
    );
    assert_eq!(at_limit, Err(StoreError::Capacity), "attribution");
    assert!(
        matches!(above_limit, Ok((key, _)) if key.incarnation == SESSION_LIMIT as u64 + 1),
        "attribution: {above_limit:?}"
    );

    let report = format!(
        "UR-031 probe report\n\
         rank A (gid 2): 1 resident session + {} open/close cycles in {:?}; \
         rmds.next_incarnation={counter_a}, s/ rows={rows_a}, live sessions={live_a}, \
         WAL tail={wal_records_a}, checkpoint generations written={checkpoints_a}\n\
         rank A, 4,097th allocation (client 30001): events={:?}, fatal_error={:?}, \
         session replies to the new client={:?}, resident session served afterwards={}\n\
         rank A store after the refusal: rmds.next_incarnation={counter_after_a}, s/ rows={rows_after_a}\n\
         successor B (gid 3): loaded rows={rows_b} ({closed_b} Closed), \
         resident session served after reconnect={resident_served_b}\n\
         successor B, next new OPEN (client 30002): events={:?}, fatal_error={:?}, \
         session replies to the new client={:?}, resident session served afterwards={}",
        SESSION_LIMIT - 1,
        cycles,
        obs_a.events,
        obs_a.fatal,
        obs_a.replies,
        resident_served_a,
        obs_b.events,
        obs_b.fatal,
        obs_b.replies,
        resident_served_after_b,
    );
    eprintln!("{report}");
    assert!(
        obs_a.correct() && resident_served_a && obs_b.correct() && resident_served_after_b,
        "EXPECTED: the 4,097th lifetime session incarnation gets an MClientSession \
         REJECT (or OPEN) and the rank keeps serving; a successor does the same.\n{report}"
    );
}

/// Control, not the defect. With every production default, including
/// `rmds_max_checkpoint_generations = 64`, find which limit stops an open/close
/// loop first. This bounds how the default configuration reaches UR-031.
#[tokio::test]
async fn ur031_control_default_limits_first_stop() {
    let backend = MemoryBackend::default();
    let defaults = Limits::default();
    seed(&backend, &defaults).await;
    let mut a = Rank::load(&backend, 2, &defaults).await;
    a.recover().await;
    let mut outcome = None;
    for i in 1..=SESSION_LIMIT as u64 + 1 {
        let client = 10_000 + i;
        let peer = Peer::new(client as u32);
        let open = a.observe_new_open(client, &peer).await;
        if !open.replies.contains(&SessionOp::OPEN) {
            outcome = Some(format!("cycle {i}: OPEN not answered: {open:?}"));
            break;
        }
        peer.clear();
        if !a.try_close(client, &peer).await {
            outcome = Some(format!(
                "cycle {i}: CLOSE not completed; fatal_error={:?}; session state present={}",
                a.server.fatal_error(),
                a.sessions.get(client).is_some()
            ));
            break;
        }
    }
    let (counter, rows) = store_facts(&backend);
    eprintln!(
        "UR-031 control (all defaults): {}; rmds.next_incarnation={counter}, s/ rows={rows}, \
         checkpoint generations written={}, fatal_error={:?}",
        outcome.as_deref().unwrap_or("no stop"),
        checkpoints(&backend),
        a.server.fatal_error()
    );
    a.task.abort();
}
