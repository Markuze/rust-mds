//! Probe for canonical issue UR-005 (claude-ultra-review, HEAD 57c30b3) at the
//! daemon boundary: the production `Server` over the in-memory store worker.
//!
//! A client SETATTR with CEPH_SETATTR_SIZE on a directory must get EISDIR. The
//! rank must stay in service, and a successor must load the store. At HEAD the
//! engine commits the request; the reply check latches `fatal_error`
//! (server.rs:1485-1497), and `Server::from_loaded` (server/runtime.rs:307,
//! 350) rejects the committed state. The daemon turns that error into
//! "checked persistent restore: ..." and fails (daemon.rs:593-611).
use crate::{
    persistence::EventKind,
    server::Server,
    session::SessionMap,
    test_backend::MemoryBackend,
    test_runtime::{Peer, Worker, send},
};
use denc::Message;
use engine::EngineConfig;
use proto::{MClientCaps, MClientReply, MClientRequest, MClientSession, MdsOp, SessionOp};
use std::time::Duration;

/// `Worker::settle` without its fatal_error assertion: stop at a fail-stop.
async fn settle(worker: &mut Worker, server: &mut Server, sessions: &mut SessionMap) {
    for _ in 0..4096 {
        server.pump(sessions, 32);
        if server.fatal_error().is_some() {
            return;
        }
        if server.pending_storage() > 0 {
            let event = worker.event().await;
            server.on_storage_event(sessions, event.owner.unwrap(), event.operation, event.kind);
        } else if !server.has_work() {
            return;
        }
    }
    panic!("worker did not settle");
}

/// Settle and acknowledge cap revokes like a well-behaved client.
async fn drive(worker: &mut Worker, server: &mut Server, sessions: &mut SessionMap, peer: &Peer) {
    let mut seen = 0;
    for _ in 0..64 {
        settle(worker, server, sessions).await;
        if server.fatal_error().is_some() {
            return;
        }
        let batch = {
            let output = peer.output.lock().unwrap();
            let batch = output[seen..].to_vec();
            seen = output.len();
            batch
        };
        let mut acked = false;
        for raw in batch
            .into_iter()
            .filter(|raw| raw.msg_type == proto::msg_type::CLIENT_CAPS)
        {
            let cap = MClientCaps::from_raw(raw).unwrap();
            if cap.op != proto::CapOp::REVOKE {
                continue;
            }
            send(
                server,
                sessions,
                42,
                peer,
                MClientCaps {
                    op: proto::CapOp::UPDATE,
                    ino: cap.ino,
                    cap_id: cap.cap_id,
                    seq: cap.seq,
                    issue_seq: cap.issue_seq,
                    caps: cap.caps,
                    wanted: cap.wanted,
                    migrate_seq: cap.migrate_seq,
                    ..Default::default()
                },
            );
            acked = true;
        }
        if !acked {
            return;
        }
    }
}

fn reply(peer: &Peer, tid: u64) -> Option<MClientReply> {
    peer.output
        .lock()
        .unwrap()
        .iter()
        .filter(|raw| raw.msg_type == proto::msg_type::CLIENT_REPLY)
        .map(|raw| MClientReply::from_raw(raw.clone()).unwrap())
        .filter(|r| r.tid == tid)
        .last()
}

/// What the successor store worker handed to `Server::from_loaded`.
#[derive(Debug)]
#[allow(dead_code)] // Read through Debug in the evidence log.
struct LoadedView {
    checkpoint_covered_seq: u64,
    /// Size of the directory in the loaded checkpoint.
    checkpoint_dir_size: Option<u64>,
    /// Lifecycle jobs of the directory in the loaded checkpoint.
    checkpoint_dir_jobs: Vec<String>,
    /// WAL records above the checkpoint, replayed by `replay_record`.
    wal_records: Vec<String>,
}

#[derive(Debug)]
#[allow(dead_code)] // Read through Debug in the evidence log.
struct Outcome {
    /// `Server::fatal_error()` after the SETATTR (Daemon::check_failure bails on it).
    fatal_error: Option<String>,
    /// Result code of the reply to the SETATTR, if one was sent.
    reply: Option<i32>,
    loaded: Option<LoadedView>,
    /// `Server::from_loaded` on a successor worker over the same store.
    successor_load: Result<(), String>,
}

async fn run(size: u64, old_size: u64) -> Outcome {
    let backend = MemoryBackend::default();
    let config = EngineConfig::default();
    let (loaded, mut worker) = Worker::load(backend.clone(), 1, true, config.clone()).await;
    let mut server = worker.server(loaded);
    let mut sessions = SessionMap::default();
    worker.ready(&mut server, &mut sessions).await;
    let peer = Peer::new(42);
    send(
        &mut server,
        &mut sessions,
        42,
        &peer,
        MClientSession::new(SessionOp::REQUEST_OPEN, 0),
    );
    worker.settle(&mut server, &mut sessions).await;
    let mut mkdir = MClientRequest::new(1, MdsOp::MKDIR);
    mkdir.path = proto::FilePath::new(1, "d");
    mkdir.head.flags = proto::request::request_flags::WANT_DENTRY;
    mkdir.head.args = proto::request::MknodArgs {
        mode: 0o755,
        rdev: 0,
    }
    .to_args();
    send(&mut server, &mut sessions, 42, &peer, mkdir);
    drive(&mut worker, &mut server, &mut sessions, &peer).await;
    let made = reply(&peer, 1).expect("MKDIR reply");
    assert_eq!(made.result, 0, "MKDIR setup");
    let dir = made.trace.target.unwrap().ino;
    peer.clear();

    let mut setattr = MClientRequest::new(2, MdsOp::SETATTR);
    setattr.path = proto::FilePath::new(dir, "");
    setattr.head.args = proto::request::SetattrArgs {
        mask: proto::types::setattr::SIZE,
        size,
        old_size,
        ..Default::default()
    }
    .to_args();
    send(&mut server, &mut sessions, 42, &peer, setattr);
    drive(&mut worker, &mut server, &mut sessions, &peer).await;
    let fatal_error = server.fatal_error().map(str::to_owned);
    let answer = reply(&peer, 2).map(|r| r.result);
    if fatal_error.is_none() {
        // The rank lived: publish a checkpoint of the committed state.
        server.request_checkpoint();
        settle(&mut worker, &mut server, &mut sessions).await;
        assert!(server.fatal_error().is_none(), "{:?}", server.fatal_error());
    }
    worker.stop().await;
    drop(server);

    // Restart or standby takeover over the same store.
    let mut next = Worker::launch(backend.clone(), 4, false, false, config.clone());
    let event = next.event().await;
    let (loaded, successor_load) = match event.kind {
        EventKind::Loaded(loaded) => {
            let view = LoadedView {
                checkpoint_covered_seq: loaded.state.covered_seq,
                checkpoint_dir_size: loaded
                    .state
                    .inodes
                    .iter()
                    .find(|i| i.core.ino == dir)
                    .map(|i| i.core.size),
                checkpoint_dir_jobs: loaded
                    .state
                    .jobs
                    .iter()
                    .filter(|j| j.ino == dir)
                    .map(|j| format!("{:?}", j.kind))
                    .collect(),
                wal_records: loaded
                    .records
                    .iter()
                    .map(|(seq, r)| format!("seq {seq} {:?}", r.kind))
                    .collect(),
            };
            let load = Server::from_loaded(
                "a".into(),
                config.default_pool(),
                1,
                *loaded,
                config.clone(),
                &store::Limits::default(),
                next.tx.clone(),
                1,
                10000,
                Duration::from_secs(3600),
            )
            .map(|_| ());
            (Some(view), load)
        }
        EventKind::Failed(e) => (None, Err(format!("store worker load failed: {e:?}"))),
        _ => (None, Err("unexpected first worker event".into())),
    };
    next.stop().await;
    Outcome {
        fatal_error,
        reply: answer,
        loaded,
        successor_load,
    }
}

fn assert_correct(case: &str, o: &Outcome) {
    eprintln!("UR-005 daemon {case}: {o:#?}");
    assert!(
        o.successor_load.is_ok(),
        "UR-005 daemon {case}: successor Server::from_loaded rejects the store: {:?}",
        o.successor_load
    );
    assert_eq!(
        o.fatal_error, None,
        "UR-005 daemon {case}: one client SETATTR fail-stops the rank"
    );
    assert_eq!(
        o.reply,
        Some(-21),
        "UR-005 daemon {case}: SETATTR SIZE on a directory must get -EISDIR"
    );
}

/// libcephfs `ceph_truncate(cmount, "/d", 1)` shape: size 1, old_size 0.
#[tokio::test]
async fn ur005_daemon_setattr_size_grow_on_directory() {
    let o = run(1, 0).await;
    assert_correct("grow /d size=1 old_size=0", &o);
}

/// Raw-wire shape: size 0, old_size 1 on a directory without its own layout.
#[tokio::test]
async fn ur005_daemon_setattr_size_shrink_on_directory() {
    let o = run(0, 1).await;
    assert_correct("shrink /d size=0 old_size=1", &o);
}
