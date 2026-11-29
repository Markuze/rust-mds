//! UR-025 probe: LOOKUPHASH (0x102) through the production daemon path
//! (`dispatch_client_raw` -> `Server<DaemonJournal>` runtime -> `send_effects`).
//!
//! Correct behaviour (C++ reference): `Server::dispatch_client_request` handles LOOKUPHASH
//! with `handle_client_lookup_ino` (Server.cc:2842-2844), and
//! `MClientReply(const MClientRequest&)` copies the request op (MClientReply.h:379).
//! The request shape follows `Client::lookup_hash` (Client.cc:10877):
//! path = #ino, path2 = #dirino/<rjenkins hash of the name>.
use super::*;
use crate::test_runtime::{Peer, send};
use proto::{MClientRequest, MClientSession, MdsOp, SessionOp};

/// No inode has this number in a new file system (not MDS-private either).
const MISSING: u64 = 0x1_0000_0999;
const ESTALE: i32 = -116;

fn by_ino(tid: u64, op: MdsOp, ino: u64) -> MClientRequest {
    let mut m = MClientRequest::new(tid, op);
    m.path = proto::FilePath::new(ino, "");
    if op == MdsOp::LOOKUPHASH {
        m.path2 = proto::FilePath::new(1, "3735928559");
    }
    m
}

fn replies(peer: &Peer, tid: u64) -> Vec<(MdsOp, i32)> {
    peer.output
        .lock()
        .unwrap()
        .iter()
        .filter(|raw| raw.msg_type == proto::msg_type::CLIENT_REPLY)
        .map(|raw| proto::MClientReply::from_raw(raw.clone()).unwrap())
        .filter(|r| r.tid == tid)
        .map(|r| (r.op, r.result))
        .collect()
}

/// Same steps as `settle`, without its unwraps (they would panic first after a fail-stop).
async fn turn(d: &mut Daemon) {
    for _ in 0..64 {
        if let Some(server) = &mut d.server {
            server.pump(&mut d.sessions, 32);
        }
        let mut events = Vec::new();
        if let Some(rx) = &mut d.test_storage_rx {
            while let Ok(event) = rx.try_recv() {
                events.push(event);
            }
        }
        for event in events {
            let _ = d.on_storage_event(event);
        }
        let _ = d.drive_phase();
        d.sessions.drain_output(32);
        tokio::task::yield_now().await;
    }
}

async fn open(d: &mut Daemon, client: u64) -> Peer {
    let peer = Peer::new(client as u32);
    send(
        d.server.as_mut().unwrap(),
        &mut d.sessions,
        client,
        &peer,
        MClientSession::new(SessionOp::REQUEST_OPEN, 0),
    );
    settle(d).await;
    assert!(d.sessions.get(client).unwrap().is_open());
    peer
}

fn request(d: &mut Daemon, client: u64, peer: &Peer, m: MClientRequest) {
    send(d.server.as_mut().unwrap(), &mut d.sessions, client, peer, m);
}

/// The error that makes the daemon process exit (daemon.rs:802-815), if any.
fn failure(d: &Daemon) -> Option<String> {
    d.check_failure().err().map(|e| e.to_string())
}

#[tokio::test]
async fn ur025_daemon_lookuphash_of_a_live_inode_keeps_the_rank_up() {
    let (mut d, _, _) = offline_daemon().await;
    let a = open(&mut d, 42).await;
    let b = open(&mut d, 43).await;
    // Controls: LOOKUPINO of the root inode, driven by the same `turn`, for both clients.
    request(&mut d, 42, &a, by_ino(1, MdsOp::LOOKUPINO, 1));
    turn(&mut d).await;
    assert_eq!(replies(&a, 1), vec![(MdsOp::LOOKUPINO, 0)]);
    request(&mut d, 43, &b, by_ino(1, MdsOp::LOOKUPINO, 1));
    turn(&mut d).await;
    assert_eq!(replies(&b, 1), vec![(MdsOp::LOOKUPINO, 0)]);
    assert_eq!(failure(&d), None);
    // Trigger: one LOOKUPHASH of the same inode.
    request(&mut d, 42, &a, by_ino(2, MdsOp::LOOKUPHASH, 1));
    turn(&mut d).await;
    let hash = replies(&a, 2);
    let after = failure(&d);
    // The second client asks again after it.
    request(&mut d, 43, &b, by_ino(2, MdsOp::LOOKUPINO, 1));
    turn(&mut d).await;
    let other = replies(&b, 2);
    eprintln!("UR-025 daemon live inode: LOOKUPHASH tid 2 replies (op, result) = {hash:?}");
    eprintln!("UR-025 daemon live inode: check_failure() = {after:?}");
    eprintln!(
        "UR-025 daemon live inode: client 43 LOOKUPINO tid 2 (after the trigger) replies = {other:?}"
    );
    assert_eq!(
        hash,
        vec![(MdsOp::LOOKUPHASH, 0)],
        "the LOOKUPHASH reply must echo op 0x102 (MClientReply.h:379)"
    );
    assert_eq!(after, None, "one LOOKUPHASH must not fail-stop the rank");
    assert_eq!(
        other,
        vec![(MdsOp::LOOKUPINO, 0)],
        "the rank must still serve other clients"
    );
    stop_offline(&d);
}

#[tokio::test]
async fn ur025_daemon_lookuphash_of_a_missing_inode_keeps_the_rank_up() {
    let (mut d, _, _) = offline_daemon().await;
    let a = open(&mut d, 42).await;
    // Control: LOOKUPINO of an unknown inode gets ESTALE with op 0x104.
    request(&mut d, 42, &a, by_ino(1, MdsOp::LOOKUPINO, MISSING));
    turn(&mut d).await;
    assert_eq!(replies(&a, 1), vec![(MdsOp::LOOKUPINO, ESTALE)]);
    assert_eq!(failure(&d), None);
    // Trigger: LOOKUPHASH of the same unknown inode (error-reply path).
    request(&mut d, 42, &a, by_ino(2, MdsOp::LOOKUPHASH, MISSING));
    turn(&mut d).await;
    let hash = replies(&a, 2);
    let after = failure(&d);
    eprintln!("UR-025 daemon missing inode: LOOKUPHASH tid 2 replies (op, result) = {hash:?}");
    eprintln!("UR-025 daemon missing inode: check_failure() = {after:?}");
    assert_eq!(
        hash,
        vec![(MdsOp::LOOKUPHASH, ESTALE)],
        "the ESTALE reply must echo op 0x102 (MClientReply.h:379)"
    );
    assert_eq!(after, None, "one LOOKUPHASH must not fail-stop the rank");
    stop_offline(&d);
}
