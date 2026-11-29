//! Area-editor offline checks at HEAD 57c30b3 (scratch copy only).
//! Each test asserts the correct behaviour, so it fails at HEAD when the defect exists.

use super::*;

/// Deliver one storage command like `Fixture::complete`, without its
/// no-fatal assertion, so the test can observe a fail-stop.
fn deliver(f: &mut Fixture, command: Command) {
    let event = match command.kind {
        CommandKind::Append { seq, .. } => EventKind::Committed(seq),
        CommandKind::Open(identity) => {
            let key = *f.durable_keys.entry(identity.client).or_insert_with(|| {
                let key = SessionKey {
                    client: identity.client,
                    incarnation: f.next_incarnation,
                };
                f.next_incarnation += 1;
                key
            });
            EventKind::Opened(SessionRecord {
                key,
                identity,
                lifecycle: SessionLifecycle::Open,
                cleanup_seq: None,
            })
        }
        other => {
            f.complete(Command {
                owner: command.owner,
                operation: command.operation,
                kind: other,
            });
            return;
        }
    };
    f.server
        .on_storage_event(&mut f.sessions, command.owner, command.operation, event);
}

fn settle_unchecked(f: &mut Fixture) {
    for _ in 0..4096 {
        if f.server.fatal_error().is_some() {
            return;
        }
        f.server.pump(&mut f.sessions, 32);
        if let Ok(command) = f.commands.try_recv() {
            deliver(f, command);
        } else if !f.server.has_work() {
            return;
        }
    }
}

fn replies(peer: &Peer, tid: u64) -> usize {
    peer.output
        .lock()
        .unwrap()
        .iter()
        .filter(|raw| raw.msg_type == proto::msg_type::CLIENT_REPLY)
        .filter(|raw| MClientReply::from_raw((*raw).clone()).unwrap().tid == tid)
        .count()
}

fn mkdir(tid: u64, name: &'static str) -> proto::MClientRequest {
    let mut request = proto::MClientRequest::new(tid, MdsOp::MKDIR);
    request.path = WireFilePath::new(1, name);
    request
}

#[test]
fn editor_ur039_owned_reply_to_fencing_session_keeps_rank() {
    let mut f = Fixture::new();
    let (tx, mut evictions) = mpsc::channel(4);
    f.server.set_evict_channel(tx);
    let a = Peer::new(10);
    f.open(42, &a);
    a.clear();
    f.send(42, &a, mkdir(2, "ur039"));
    f.server.request_eviction(&mut f.sessions, 42);
    assert_eq!(f.sessions.get(42).unwrap().state, SessionState::Fencing);
    assert_eq!(evictions.try_recv().unwrap().client, 42);
    settle_unchecked(&mut f);
    println!(
        "UR-039: fatal_error {:?}; tid 2 replies {}",
        f.server.fatal_error(),
        replies(&a, 2)
    );
    assert!(
        f.server.fatal_error().is_none(),
        "UR-039: owned reply to a Fencing session fail-stops the rank"
    );
}

#[test]
fn editor_ur040_duplicate_open_with_reply_in_flight_keeps_rank() {
    let mut f = Fixture::new();
    let a = Peer::new(10);
    f.open(42, &a);
    a.clear();
    f.send(42, &a, mkdir(2, "ur040"));
    f.send(42, &a, MClientSession::new(SessionOp::REQUEST_OPEN, 0));
    let state = f.sessions.get(42).unwrap().state;
    settle_unchecked(&mut f);
    println!(
        "UR-040a: state after duplicate OPEN {state:?}; fatal_error {:?}; tid 2 replies {}",
        f.server.fatal_error(),
        replies(&a, 2)
    );
    assert!(
        f.server.fatal_error().is_none(),
        "UR-040: duplicate OPEN on the attached connection fail-stops the rank"
    );
}

#[test]
fn editor_ur040_duplicate_open_drops_next_request() {
    let mut f = Fixture::new();
    let a = Peer::new(10);
    f.open(42, &a);
    a.clear();
    f.send(42, &a, MClientSession::new(SessionOp::REQUEST_OPEN, 0));
    let state = f.sessions.get(42).unwrap().state;
    f.send(42, &a, mkdir(3, "ur040b"));
    settle_unchecked(&mut f);
    println!(
        "UR-040b: state after duplicate OPEN {state:?}; final state {:?}; fatal_error {:?}; tid 3 replies {}",
        f.sessions.get(42).map(|s| s.state),
        f.server.fatal_error(),
        replies(&a, 3)
    );
    assert_eq!(state, SessionState::Open, "UR-040: duplicate OPEN leaves Open");
    assert_eq!(replies(&a, 3), 1, "UR-040: request sent after a duplicate OPEN is dropped");
}

#[test]
fn editor_ur041_open_over_row_limit_is_rejected_before_store() {
    let mut f = Fixture::new();
    let a = Peer::new(10);
    let mut msg = MClientSession::new(SessionOp::REQUEST_OPEN, 0);
    for i in 0..129 {
        msg.metadata.insert(format!("k{i:03}"), "v".into());
    }
    f.send(42, &a, msg);
    let command = f.commands.try_recv();
    let entries = match command.as_ref().map(|c| &c.kind) {
        Ok(CommandKind::Open(identity)) => Some(identity.metadata.len()),
        _ => None,
    };
    if let Ok(command) = command {
        // persistence.rs:880-883 maps the encode_row Capacity to this event.
        f.server.on_storage_event(
            &mut f.sessions,
            command.owner,
            command.operation,
            EventKind::Capacity("store admission/checkpoint backlog"),
        );
    }
    println!(
        "UR-041: Open command metadata entries {entries:?}; fatal_error after store Capacity {:?}",
        f.server.fatal_error()
    );
    assert_eq!(entries, None, "UR-041: a 129-entry OPEN reaches the store");
    assert!(f.server.fatal_error().is_none());
}

/// All clones share one identity, as all msgr::Connection handles share one
/// ConnShared whose peer_auth a messenger Replace overwrites (v1.rs:417-421).
#[derive(Clone)]
struct Reauth {
    peer: Peer,
    identity: Arc<Mutex<(String, Bytes)>>,
}
impl ClientLink for Reauth {
    fn connection_id(&self) -> u64 {
        self.peer.connection
    }
    fn send_raw(&self, raw: RawMessage) -> bool {
        self.peer.send_raw(raw)
    }
    fn features(&self) -> u64 {
        self.peer.features()
    }
    fn peer_addr(&self) -> EntityAddr {
        self.peer.addr
    }
    fn authenticated_identity(&self) -> Option<(String, Bytes)> {
        Some(self.identity.lock().unwrap().clone())
    }
}
fn send_link<M: Message>(f: &mut Fixture, client: u64, link: &Reauth, msg: M) {
    crate::daemon::dispatch_client_raw(
        &mut f.server,
        &mut f.sessions,
        client,
        Box::new(link.clone()),
        vec![],
        msg.to_raw(link.features()),
    );
}

#[test]
fn editor_ur042_same_connection_caps_refresh_keeps_service() {
    let mut f = Fixture::new();
    let link = Reauth {
        peer: Peer::new(10),
        identity: Arc::new(Mutex::new(("client.test".into(), Bytes::from_static(b"caps A")))),
    };
    send_link(&mut f, 42, &link, MClientSession::new(SessionOp::REQUEST_OPEN, 0));
    settle_unchecked(&mut f);
    assert!(f.sessions.get(42).unwrap().is_open());
    link.peer.clear();
    send_link(&mut f, 42, &link, mkdir(2, "ur042"));
    *link.identity.lock().unwrap() = ("client.test".into(), Bytes::from_static(b"caps B"));
    settle_unchecked(&mut f);
    let in_flight = f.server.fatal_error().map(str::to_owned);
    println!(
        "UR-042a: in-flight reply across a caps refresh: fatal_error {in_flight:?}; tid 2 replies {}",
        replies(&link.peer, 2)
    );
    assert!(in_flight.is_none(), "UR-042: in-flight reply across a caps refresh fail-stops the rank");
}

#[test]
fn editor_ur042_same_connection_caps_refresh_accepts_input() {
    let mut f = Fixture::new();
    let link = Reauth {
        peer: Peer::new(10),
        identity: Arc::new(Mutex::new(("client.test".into(), Bytes::from_static(b"caps A")))),
    };
    send_link(&mut f, 42, &link, MClientSession::new(SessionOp::REQUEST_OPEN, 0));
    settle_unchecked(&mut f);
    link.peer.clear();
    *link.identity.lock().unwrap() = ("client.test".into(), Bytes::from_static(b"caps B"));
    send_link(&mut f, 42, &link, mkdir(3, "ur042b"));
    send_link(&mut f, 42, &link, MClientSession::new(SessionOp::REQUEST_RENEWCAPS, 77));
    settle_unchecked(&mut f);
    let renew = link
        .peer
        .output
        .lock()
        .unwrap()
        .iter()
        .filter(|raw| raw.msg_type == proto::msg_type::CLIENT_SESSION)
        .filter(|raw| MClientSession::from_raw((*raw).clone()).unwrap().op == SessionOp::RENEWCAPS)
        .count();
    println!(
        "UR-042b: after a caps refresh: tid 3 replies {}; RENEWCAPS echoes {renew}; fatal_error {:?}",
        replies(&link.peer, 3),
        f.server.fatal_error()
    );
    assert_eq!(replies(&link.peer, 3), 1, "UR-042: request after a caps refresh is dropped");
}

#[test]
fn editor_ur079_waitseq_close_of_vanished_client_is_fenced() {
    let mut f = Fixture::new();
    let (tx, mut evictions) = mpsc::channel(4);
    f.server.set_evict_channel(tx);
    let a = Peer::new(10);
    f.open(42, &a);
    let ino = f.create(42, &a);
    f.sessions.pause_output(true);
    let counted = f.flush(42, ino);
    assert!(f.sessions.get_mut(42).unwrap().send(&counted));
    let seq = f.sessions.get(42).unwrap().push_seq();
    f.send(42, &a, MClientSession::new(SessionOp::REQUEST_CLOSE, seq));
    settle_unchecked(&mut f);
    let key = f.durable_keys[&42];
    let wait_seq = f
        .server
        .runtime
        .as_ref()
        .unwrap()
        .closing
        .get(&key)
        .is_some_and(|c| matches!(c.stage, CloseStage::WaitSeq));
    f.server
        .active_timers(&mut f.sessions, Instant::now() + Duration::from_secs(3600));
    let evicted = evictions.try_recv().ok().map(|e| e.client);
    println!(
        "UR-079: close in WaitSeq {wait_seq}; state {:?}; eviction after 3600 s idle {evicted:?}",
        f.sessions.get(42).map(|s| s.state)
    );
    assert!(wait_seq);
    assert_eq!(evicted, Some(42), "UR-079: a WaitSeq close is never fenced");
}
