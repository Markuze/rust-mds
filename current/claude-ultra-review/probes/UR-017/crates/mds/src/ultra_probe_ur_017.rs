//! UR-017 daemon probe (claude-ultra-review, HEAD 57c30b3).
//!
//! A real `Server` on a real store worker (`MemoryBackend`) with
//! `store::Limits::default()` receives wire requests. The last request of
//! each probe builds a record whose engine bound exceeds the daemon permit.
//! The correct behaviour is an error reply and a serving rank.

use crate::{
    server::Server,
    session::SessionMap,
    test_backend::MemoryBackend,
    test_runtime::{Peer, Worker, send},
};
use denc::Message;
use engine::EngineConfig;
use proto::{MClientReply, MClientRequest, MClientSession, MdsOp, SessionOp};

fn reply(peer: &Peer, tid: u64) -> Option<MClientReply> {
    peer.output
        .lock()
        .unwrap()
        .iter()
        .filter(|raw| raw.msg_type == proto::msg_type::CLIENT_REPLY)
        .map(|raw| MClientReply::from_raw(raw.clone()).unwrap())
        .find(|r| r.tid == tid)
}

fn mkdir(parent: u64, name: &str, tid: u64) -> MClientRequest {
    let mut m = MClientRequest::new(tid, MdsOp::MKDIR);
    m.path = proto::FilePath::new(parent, name.to_string());
    m.head.flags = proto::request::request_flags::WANT_DENTRY;
    m.head.args = proto::request::RequestArgs::with_mkdir_mode(0o755);
    m
}

fn create(parent: u64, name: &str, tid: u64, pool: i64) -> MClientRequest {
    let mut m = MClientRequest::new(tid, MdsOp::CREATE);
    m.path = proto::FilePath::new(parent, name.to_string());
    m.head.flags = proto::request::request_flags::WANT_DENTRY;
    m.head.args = proto::request::OpenArgs {
        flags: proto::open_flags::CREAT | proto::open_flags::RDWR,
        mode: 0o644,
        pool: pool.try_into().unwrap(),
        ..Default::default()
    }
    .to_args();
    m
}

/// A serving rank 0 with one open client session (client 42).
async fn serving() -> (Worker, Server, SessionMap, Peer) {
    let (loaded, mut worker) =
        Worker::load(MemoryBackend::default(), 1, true, EngineConfig::default()).await;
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
    (worker, server, sessions, peer)
}

/// Send a setup request that must succeed. Return the target ino.
async fn ok(
    worker: &mut Worker,
    server: &mut Server,
    sessions: &mut SessionMap,
    peer: &Peer,
    m: MClientRequest,
) -> u64 {
    let tid = m.tid;
    send(server, sessions, 42, peer, m);
    worker.settle(server, sessions).await;
    let r = reply(peer, tid).unwrap_or_else(|| panic!("no reply for setup tid {tid}"));
    assert_eq!(r.result, 0, "setup tid {tid}");
    peer.clear();
    r.trace.target.as_ref().map_or(0, |t| t.ino)
}

/// Send the probe request. Settle without the harness assertion on fatal
/// errors. Return (fatal_error, reply result).
async fn probe(
    worker: &mut Worker,
    server: &mut Server,
    sessions: &mut SessionMap,
    peer: &Peer,
    m: MClientRequest,
) -> (Option<String>, Option<i32>) {
    let tid = m.tid;
    send(server, sessions, 42, peer, m);
    for _ in 0..4096 {
        server.pump(sessions, 32);
        if server.fatal_error().is_some() {
            break;
        }
        if server.pending_storage() > 0 {
            let event = worker.event().await;
            server.on_storage_event(sessions, event.owner.unwrap(), event.operation, event.kind);
        } else if !server.has_work() {
            break;
        }
    }
    (
        server.fatal_error().map(str::to_owned),
        reply(peer, tid).map(|r| r.result),
    )
}

fn verdict(label: &str, fatal: Option<String>, result: Option<i32>) {
    println!("UR-017 daemon probe: {label} -> fatal_error {fatal:?}, reply {result:?}");
    assert!(
        fatal.is_none() && result.is_some(),
        "UR-017 defect (daemon): {label} sets fatal_error {fatal:?} and the client gets reply \
         {result:?}. daemon.rs check_failure turns a fatal_error into \"metadata service \
         fail-stop: ...\"; expected a reply and a serving rank"
    );
}

/// Any client with rw: a chain of 253 directories, then MKDIR at depth 254.
#[tokio::test]
async fn ur017_daemon_mkdir_at_depth_254_must_reply_not_fail_stop() {
    let (mut worker, mut server, mut sessions, peer) = serving().await;
    // Control: depths 1..=253 succeed through the daemon path.
    let mut dir = 1u64;
    for tid in 1..=253u64 {
        dir = ok(&mut worker, &mut server, &mut sessions, &peer, mkdir(dir, "d", tid)).await;
    }
    let (fatal, result) = probe(&mut worker, &mut server, &mut sessions, &peer, mkdir(dir, "d", 254)).await;
    verdict("MKDIR at depth 254", fatal, result);
}

/// A client allowed to set vxattrs: SETXATTR ceph.dir.subvolume=1 on a
/// directory with 300 files (the hinted scenario).
#[tokio::test]
async fn ur017_daemon_subvolume_adoption_of_300_files_must_reply_not_fail_stop() {
    let (mut worker, mut server, mut sessions, peer) = serving().await;
    let pool = worker.config.default_pool();
    let v = ok(&mut worker, &mut server, &mut sessions, &peer, mkdir(1, "v", 1)).await;
    for n in 0..300u64 {
        let m = create(v, &format!("f{n}"), 2 + n, pool);
        ok(&mut worker, &mut server, &mut sessions, &peer, m).await;
    }
    let mut m = MClientRequest::new(1000, MdsOp::SETXATTR);
    m.path = proto::FilePath::new(v, "");
    m.path2 = proto::FilePath::new(0, "ceph.dir.subvolume");
    m.data = denc::Bytes::from_static(b"1");
    let (fatal, result) = probe(&mut worker, &mut server, &mut sessions, &peer, m).await;
    verdict("SETXATTR ceph.dir.subvolume=1 on /v (300 files)", fatal, result);
}
