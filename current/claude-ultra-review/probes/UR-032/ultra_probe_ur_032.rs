//! UR-032 probe (claude-ultra-review, HEAD 57c30b3). One client's malformed,
//! unexpected or oversize message must fault only that client. The rank must
//! keep serving every other session.
//!
//! C++ reference behaviour:
//! - `decode_message` returns null for an unknown type and when
//!   `decode_payload` throws `buffer::error` (src/msg/Message.cc:980-986,
//!   1014-1030). `ms_die_on_bad_msg` is a dev-level debug option.
//! - `ProtocolV1` then calls `_fault()` on that one connection
//!   (src/msg/async/ProtocolV1.cc:957-962).
//! - `Server::handle_client_session` answers an unknown session op with REJECT
//!   and evicts only that client (src/mds/Server.cc:888-894).
//!
//! Every case uses the production `Server<DaemonJournal>` fixture
//! (`offline_daemon`). `Daemon::check_failure` is the predicate that makes the
//! daemon run loop shut down and return an error (daemon.rs:331-335).
use super::*;

/// The client that sends the bad message.
const BAD: u64 = 42;
/// A well-behaved client with an open session.
const PEER: u64 = 43;
/// A client without a session.
const NEW: u64 = 44;
/// Request tid of the peer's MKDIR.
const PEER_TID: u64 = 7;

fn send(d: &mut Daemon, client: u64, link: &Link, raw: denc::RawMessage) {
    dispatch_client_raw(
        d.server.as_mut().unwrap(),
        &mut d.sessions,
        client,
        Box::new(link.clone()),
        vec![],
        raw,
    );
}

/// `settle` without `unwrap` or a timeout panic, so a fail-stop stays observable.
async fn drive(d: &mut Daemon) {
    for _ in 0..256 {
        d.refresh_authority();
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
        d.refresh_authority();
        d.sessions.drain_output(32);
        let _ = d.drive_phase();
        d.release_held();
        if d.server
            .as_ref()
            .is_none_or(|s| s.pending_storage() == 0 && !s.has_work())
        {
            break;
        }
        tokio::task::yield_now().await;
    }
}

async fn open(d: &mut Daemon, client: u64, link: &Link) {
    send(
        d,
        client,
        link,
        proto::MClientSession::new(proto::SessionOp::REQUEST_OPEN, 0).to_raw(denc::features::ALL),
    );
    drive(d).await;
    assert!(
        d.sessions.get(client).is_some_and(|s| s.is_open()),
        "fixture: client {client} must open"
    );
}

/// Client `PEER` sends one MKDIR. Returns the result of every reply to it.
async fn peer_mkdir(d: &mut Daemon, link: &Link, name: &str) -> Vec<i32> {
    let mut mkdir = proto::MClientRequest::new(PEER_TID, proto::MdsOp::MKDIR);
    mkdir.path = proto::FilePath::new(1, name.to_owned());
    send(d, PEER, link, mkdir.to_raw(denc::features::ALL));
    drive(d).await;
    link.0
        .lock()
        .unwrap()
        .iter()
        .filter(|m| m.msg_type == proto::msg_type::CLIENT_REPLY)
        .filter_map(|m| proto::MClientReply::from_raw(m.clone()).ok())
        .filter(|r| r.tid == PEER_TID)
        .map(|r| r.result)
        .collect()
}

fn empty(msg_type: u16) -> denc::RawMessage {
    denc::RawMessage::new(msg_type, 2, 1, denc::Bytes::new())
}

/// REQUEST_OPEN whose `hostname` value is `n` bytes of 0xFF. The raw front is
/// about `n` bytes. Lossy decode turns each 0xFF byte into U+FFFD (3 bytes).
fn ff_open(n: usize) -> denc::RawMessage {
    let mut m = proto::MClientSession::new(proto::SessionOp::REQUEST_OPEN, 0);
    m.metadata.insert("hostname".into(), "A".repeat(n));
    let mut raw = m.to_raw(denc::features::ALL);
    let mut front = raw.front.to_vec();
    let start = front.windows(8).position(|w| w == b"AAAAAAAA").unwrap();
    assert!(front[start..start + n].iter().all(|&b| b == b'A'));
    front[start..start + n].fill(0xFF);
    raw.front = front.into();
    raw
}

/// The hint case: invert `truncated_cap_packets_fail_stop_but_metrics_remain_tolerant`.
#[tokio::test]
async fn ur032_one_truncated_client_caps_must_not_stop_the_rank() {
    let (mut d, _, _) = offline_daemon().await;
    let (bad, peer) = (Link::default(), Link::default());
    open(&mut d, BAD, &bad).await;
    open(&mut d, PEER, &peer).await;
    // One CLIENT_CAPS with an empty front: MClientCaps decode needs the fixed head.
    send(&mut d, BAD, &bad, empty(proto::msg_type::CLIENT_CAPS));
    let fatal = d.server.as_ref().unwrap().fatal_error().map(str::to_owned);
    let exit = d.check_failure().err().map(|e| e.to_string());
    let served = peer_mkdir(&mut d, &peer, "ur032").await;
    println!("UR-032 hint case: server.fatal_error() = {fatal:?}");
    println!("UR-032 hint case: daemon.check_failure() = {exit:?}");
    println!("UR-032 hint case: client {PEER} MKDIR reply results = {served:?}");
    assert_eq!(
        fatal, None,
        "one truncated CLIENT_CAPS from client {BAD} set the rank-wide fatal error"
    );
    assert_eq!(exit, None, "the daemon run loop shuts down on this error");
    assert_eq!(served, vec![0], "client {PEER} must still be served");
    stop_offline(&d);
}

/// Control: the same fixture and order with a well-formed message from client 42.
#[tokio::test]
async fn ur032_control_well_formed_message_keeps_the_rank_serving() {
    let (mut d, _, _) = offline_daemon().await;
    let (bad, peer) = (Link::default(), Link::default());
    open(&mut d, BAD, &bad).await;
    open(&mut d, PEER, &peer).await;
    send(
        &mut d,
        BAD,
        &bad,
        proto::MClientSession::new(proto::SessionOp::REQUEST_RENEWCAPS, 1)
            .to_raw(denc::features::ALL),
    );
    let exit = d.check_failure().err().map(|e| e.to_string());
    let served = peer_mkdir(&mut d, &peer, "ur032").await;
    println!("UR-032 control: check_failure = {exit:?}; client {PEER} MKDIR = {served:?}");
    assert_eq!(exit, None);
    assert_eq!(served, vec![0]);
    stop_offline(&d);
}

/// Every single-client trigger that the UR-032 members name, one fresh rank each.
#[tokio::test]
async fn ur032_each_single_client_fault_must_not_stop_the_rank() {
    let cases = [
        "T1 CLIENT_CAPS, empty front, client 42 with an open session",
        "T2 CLIENT_CAPS, empty front, client 44 without a session",
        "T3 CLIENT_CAPRELEASE, empty front, client 42",
        "T4 CLIENT_SESSION, empty front, client 44 without a session",
        "T5 CLIENT_SESSION op 1 (OPEN, MDS-only), client 42",
        "T6 CLIENT_SESSION op 13 (unknown), client 42",
        "T7 CLIENT_CAPS op 0 (GRANT, MDS-only), client 42",
        "T8 17 MiB message of unknown type 0x7fff, through on_client_raw",
        "T9 REQUEST_OPEN with 5,662,310 bytes (5.4 MiB) of 0xFF metadata, client 44",
    ];
    let mut stopped = Vec::new();
    for (i, name) in cases.iter().enumerate() {
        let (mut d, _, _) = offline_daemon().await;
        let (bad, peer, new) = (Link::default(), Link::default(), Link::default());
        open(&mut d, BAD, &bad).await;
        open(&mut d, PEER, &peer).await;
        match i {
            0 => send(&mut d, BAD, &bad, empty(proto::msg_type::CLIENT_CAPS)),
            1 => send(&mut d, NEW, &new, empty(proto::msg_type::CLIENT_CAPS)),
            2 => send(&mut d, BAD, &bad, empty(proto::msg_type::CLIENT_CAPRELEASE)),
            3 => send(&mut d, NEW, &new, empty(proto::msg_type::CLIENT_SESSION)),
            4 => send(
                &mut d,
                BAD,
                &bad,
                proto::MClientSession::new(proto::SessionOp::OPEN, 0).to_raw(denc::features::ALL),
            ),
            5 => send(
                &mut d,
                BAD,
                &bad,
                proto::MClientSession::new(proto::SessionOp(13), 0).to_raw(denc::features::ALL),
            ),
            6 => send(
                &mut d,
                BAD,
                &bad,
                proto::MClientCaps {
                    op: proto::CapOp::GRANT,
                    ino: 1,
                    ..Default::default()
                }
                .to_raw(denc::features::ALL),
            ),
            7 => {
                // No endpoint exists, so this connection cannot contact a cluster.
                let conn = d.msgr.connect(denc::EntityAddr::none(), EntityType::CLIENT);
                d.on_client_raw(
                    conn,
                    denc::RawMessage::new(0x7fff, 1, 1, vec![0u8; 17 << 20].into()),
                );
            }
            8 => send(&mut d, NEW, &new, ff_open(5_662_310)),
            _ => unreachable!(),
        }
        drive(&mut d).await;
        let exit = d.check_failure().err().map(|e| e.to_string());
        let served = peer_mkdir(&mut d, &peer, &format!("ur032-{i}")).await;
        println!(
            "UR-032 {name}: check_failure = {exit:?}; client {PEER} MKDIR = {served:?}; \
             client {BAD} open = {}; client {NEW} session = {}",
            d.sessions.get(BAD).is_some_and(|s| s.is_open()),
            d.sessions.get(NEW).is_some(),
        );
        if exit.is_some() || served != vec![0] {
            stopped.push(format!(
                "{name}: {exit:?}, client {PEER} results {served:?}"
            ));
        }
        stop_offline(&d);
    }
    assert!(
        stopped.is_empty(),
        "{} of {} single-client faults stopped the whole rank:\n{}",
        stopped.len(),
        cases.len(),
        stopped.join("\n")
    );
}

/// Control for T9: the same raw size with ASCII metadata does not expand, so
/// the OPEN fits the 16 MiB opening budget. The 0xFF expansion is the trigger.
#[tokio::test]
async fn ur032_control_ascii_open_of_the_same_size_is_admitted() {
    let (mut d, _, _) = offline_daemon().await;
    let (peer, new) = (Link::default(), Link::default());
    open(&mut d, PEER, &peer).await;
    let mut m = proto::MClientSession::new(proto::SessionOp::REQUEST_OPEN, 0);
    m.metadata.insert("hostname".into(), "A".repeat(5_662_310));
    send(&mut d, NEW, &new, m.to_raw(denc::features::ALL));
    drive(&mut d).await;
    let exit = d.check_failure().err().map(|e| e.to_string());
    let opened = d.sessions.get(NEW).is_some_and(|s| s.is_open());
    let served = peer_mkdir(&mut d, &peer, "ur032").await;
    println!(
        "UR-032 control ASCII OPEN: check_failure = {exit:?}; client {NEW} open = {opened}; \
         client {PEER} MKDIR = {served:?}"
    );
    assert_eq!(exit, None);
    assert!(opened);
    assert_eq!(served, vec![0]);
    stop_offline(&d);
}

/// End to end: a cephx-authenticated client on a real 127.0.0.1 msgr1 socket
/// sends one CLIENT_CAPS with an empty front and has no MDS session.
#[tokio::test]
async fn ur032_wire_empty_caps_from_authenticated_sessionless_client_must_not_stop_the_rank() {
    let (mut d, _, _, mut events) = offline_daemon_loading(vec![]).await;
    let issuer = auth::service::MonTicketIssuer::new(
        d.msgr.auth().name().clone(),
        d.msgr.auth().key().clone(),
        1,
    );
    d.msgr.auth().set_rotating(issuer.mds_keystore().rotating);
    settle(&mut d).await;
    let peer = Link::default();
    open(&mut d, PEER, &peer).await;
    let (client, connection, _received, _) =
        loopback_client(&mut d, &mut events, &issuer, BAD).await;
    let before = d.check_failure().err().map(|e| e.to_string());
    assert!(connection.send(empty(proto::msg_type::CLIENT_CAPS)));
    let event = next_loopback_event(&mut events).await;
    let delivered = matches!(&event, Event::Message { msg, .. }
        if msg.msg_type == proto::msg_type::CLIENT_CAPS && msg.front.is_empty());
    d.on_msgr_event(event);
    let exit = d.check_failure().err().map(|e| e.to_string());
    let served = peer_mkdir(&mut d, &peer, "ur032").await;
    println!(
        "UR-032 wire: before = {before:?}; empty CLIENT_CAPS delivered = {delivered}; \
         client {BAD} session = {}",
        d.sessions.get(BAD).is_some()
    );
    println!("UR-032 wire: daemon.check_failure() = {exit:?}");
    println!("UR-032 wire: client {PEER} MKDIR reply results = {served:?}");
    assert_eq!(
        before, None,
        "fixture: the rank serves before the bad message"
    );
    assert!(delivered, "fixture: msgr1 delivers the empty CLIENT_CAPS");
    assert_eq!(
        exit, None,
        "one empty CLIENT_CAPS from sessionless client {BAD} stopped the rank"
    );
    assert_eq!(served, vec![0], "client {PEER} must still be served");
    client.shutdown();
    stop_offline(&d);
}
