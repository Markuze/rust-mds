//! UR-025 probe on the cfg(test) `Server<MemJournal>::handle` path. It shares
//! `request_from_proto` (server.rs:431) and the `send_effects` reply check (server.rs:1485)
//! with the production path.
//!
//! Correct behaviour (C++ reference): LOOKUPHASH is handled as LOOKUPINO
//! (Server.cc:2842-2844) and the reply copies the request op (MClientReply.h:379).
use super::*;
use denc::Message;
use engine::MemJournal;
use proto::{MClientRequest, MdsOp};

const MISSING: u64 = 0x1_0000_0999;
const ESTALE: i32 = -116;

#[derive(Clone, Default)]
struct TestLink(std::sync::Arc<std::sync::Mutex<Vec<denc::RawMessage>>>);

impl crate::session::ClientLink for TestLink {
    fn send_raw(&self, msg: denc::RawMessage) -> bool {
        self.0.lock().unwrap().push(msg);
        true
    }
    fn features(&self) -> u64 {
        denc::features::ALL
    }
    fn peer_addr(&self) -> denc::EntityAddr {
        denc::EntityAddr::new(denc::AddrType::LEGACY, "127.0.0.1:6789".parse().unwrap(), 1)
    }
}

fn test_server() -> (Server<MemJournal>, SessionMap, TestLink) {
    let mut server = Server::new("a".into(), 2, 7);
    let mut sessions = SessionMap::default();
    let link = TestLink::default();
    sessions.handle(
        4100,
        Box::new(link.clone()),
        MClientSession::new(SessionOp::REQUEST_OPEN, 0),
        vec![],
    );
    server.session_opened(&mut sessions, 4100);
    (server, sessions, link)
}

fn replies(link: &TestLink) -> Vec<(u64, MdsOp, i32)> {
    link.0
        .lock()
        .unwrap()
        .iter()
        .filter(|m| m.msg_type == proto::msg_type::CLIENT_REPLY)
        .map(|m| MClientReply::from_raw(m.clone()).unwrap())
        .map(|r| (r.tid, r.op, r.result))
        .collect()
}

fn by_ino(tid: u64, op: MdsOp, ino: u64) -> MClientRequest {
    let mut m = MClientRequest::new(tid, op);
    m.path = WireFilePath::new(ino, "");
    if op == MdsOp::LOOKUPHASH {
        m.path2 = WireFilePath::new(1, "3735928559");
    }
    m
}

/// LOOKUPINO control, then LOOKUPHASH, on one fresh server.
/// Returns (replies, fatal_error after the LOOKUPHASH).
fn run(ino: u64, expect: i32) -> (Vec<(u64, MdsOp, i32)>, Option<String>) {
    let (mut server, mut sessions, link) = test_server();
    server.handle(
        &mut sessions,
        4100,
        ClientMessage::Request(by_ino(1, MdsOp::LOOKUPINO, ino)),
    );
    assert_eq!(replies(&link), vec![(1, MdsOp::LOOKUPINO, expect)]);
    assert!(server.fatal_error().is_none());
    server.handle(
        &mut sessions,
        4100,
        ClientMessage::Request(by_ino(2, MdsOp::LOOKUPHASH, ino)),
    );
    (replies(&link), server.fatal_error().map(str::to_owned))
}

#[test]
fn ur025_lookuphash_reply_echoes_its_op_and_keeps_the_rank_up() {
    let live = run(1, 0);
    let missing = run(MISSING, ESTALE);
    eprintln!("UR-025 server live inode: replies (tid, op, result) = {:?}", live.0);
    eprintln!("UR-025 server live inode: fatal_error() = {:?}", live.1);
    eprintln!("UR-025 server missing inode: replies (tid, op, result) = {:?}", missing.0);
    eprintln!("UR-025 server missing inode: fatal_error() = {:?}", missing.1);
    assert_eq!(
        live,
        (
            vec![(1, MdsOp::LOOKUPINO, 0), (2, MdsOp::LOOKUPHASH, 0)],
            None
        ),
        "live inode: LOOKUPHASH must be answered with op 0x102 and no fail-stop"
    );
    assert_eq!(
        missing,
        (
            vec![(1, MdsOp::LOOKUPINO, ESTALE), (2, MdsOp::LOOKUPHASH, ESTALE)],
            None
        ),
        "missing inode: the ESTALE reply must carry op 0x102 and no fail-stop"
    );
}
