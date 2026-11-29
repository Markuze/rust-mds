//! UR-038 probe. A peer CLOSE tag or a peer reset (connect_seq 0 from the same
//! banner address and nonce) closes the server Connection for good. The serving
//! Session keeps that dead Connection. The next push to the session must not
//! fail-stop the whole rank.
//!
//! The daemon, its msgr1 messenger and the client messenger are real and bound
//! on 127.0.0.1:0. The trigger is a hand-driven msgr1 socket (banner, connect,
//! cephx authorizer with the CEPHX_V2 challenge round), as a modified client
//! would send it. Every server messenger event goes through the production
//! `Daemon::on_msgr_event`. `Daemon::check_failure` is the check that makes the
//! production main loop return its error (daemon.rs:331-335).

use super::*;
use msgr::wire::{ADDR_LEN, BANNER, CEPH_MDSC_PROTOCOL, ConnectMsg, ConnectReply, tag};
use proto::{MClientSession, SessionOp};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Trigger {
    /// Control: the client socket only faults. C1 stays in standby.
    None,
    /// The peer writes CEPH_MSGR_TAG_CLOSE (one byte 0x06) on C1's socket.
    Close,
    /// The peer connects from C1's banner address and nonce with connect_seq 0.
    Reset,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Push {
    /// D6 STALE at session_timeout (server/runtime/d6.rs:440-447).
    Stale,
    /// The safe reply of a MKDIR that was admitted before the trigger.
    Reply,
}

/// A msgr1 accept handshake that claims `claimed` in its banner. It follows the
/// server's CHALLENGE_AUTHORIZER, RETRY_SESSION and RETRY_GLOBAL replies.
async fn raw_handshake(
    server: denc::EntityAddr,
    claimed: denc::EntityAddr,
    issuer: &auth::service::MonTicketIssuer,
    client: u64,
    mut connect_seq: u32,
) -> (TcpStream, u8) {
    let name = AuthName::new(EntityType::CLIENT, "test");
    let key = auth::CryptoKey::generate_aes(denc::UTime::now());
    let context = AuthContext::new(name.clone(), key.clone(), auth::ENTITY_MDS);
    *context.client() = issuer.client_for(name, key, client).unwrap();
    let mut authorizer = context.build_authorizer(EntityType::MDS).unwrap();
    let mut s = TcpStream::connect(server.addr.unwrap()).await.unwrap();
    let mut out = BANNER.to_vec();
    let mut addr = bytes::BytesMut::new();
    claimed.encode_legacy(&mut addr);
    out.extend_from_slice(&addr);
    s.write_all(&out).await.unwrap();
    let mut banner = [0u8; 9 + 2 * ADDR_LEN];
    s.read_exact(&mut banner).await.unwrap();
    assert_eq!(&banner[..9], BANNER);
    let mut global_seq = 1000;
    loop {
        let c = ConnectMsg {
            features: denc::features::ALL,
            host_type: u32::from(EntityType::CLIENT.0),
            global_seq,
            connect_seq,
            protocol_version: CEPH_MDSC_PROTOCOL,
            authorizer_protocol: 2,
            authorizer_len: authorizer.bl.len() as u32,
            flags: 0,
        };
        let mut out = c.to_bytes().to_vec();
        out.extend_from_slice(&authorizer.bl);
        s.write_all(&out).await.unwrap();
        let mut rb = [0u8; ConnectReply::LEN];
        s.read_exact(&mut rb).await.unwrap();
        let r = ConnectReply::from_bytes(&rb);
        let mut reply = vec![0u8; r.authorizer_len as usize];
        s.read_exact(&mut reply).await.unwrap();
        match r.tag {
            tag::CHALLENGE_AUTHORIZER => authorizer.add_challenge(&reply).unwrap(),
            tag::RETRY_SESSION => connect_seq = r.connect_seq,
            tag::RETRY_GLOBAL => global_seq = r.global_seq + 1,
            tag::SEQ => {
                let _server_in_seq = s.read_u64_le().await.unwrap();
                s.write_all(&0u64.to_le_bytes()).await.unwrap();
                return (s, r.tag);
            }
            tag::READY => return (s, r.tag),
            t => panic!("unexpected connect reply tag {}", tag::name(t)),
        }
    }
}

/// Feed server messenger events to the production handler until `done` holds.
async fn feed_events(
    d: &mut Daemon,
    events: &mut mpsc::Receiver<Event>,
    seen: &mut Vec<String>,
    mut done: impl FnMut(&[String]) -> bool,
) {
    while !done(seen) {
        let ev = next_loopback_event(events).await;
        let name = match &ev {
            Event::Accepted { conn } => format!("Accepted({})", conn.id()),
            Event::Reset { conn } => format!("Reset({})", conn.id()),
            Event::Closed { conn } => format!("Closed({})", conn.id()),
            Event::Message { conn, msg } => format!("Message({}, type {})", conn.id(), msg.msg_type),
            Event::Connected { conn } => format!("Connected({})", conn.id()),
        };
        seen.push(name);
        d.on_msgr_event(ev);
    }
}

/// The production main loop order (daemon.rs:331-363), without unwrapping a
/// fail-stop: pump, storage completions, ordered output drain.
async fn drive(d: &mut Daemon) {
    for _ in 0..512 {
        if d.check_failure().is_err() {
            return;
        }
        d.refresh_authority();
        if let Some(server) = &mut d.server {
            server.pump(&mut d.sessions, 32);
        }
        let mut storage = Vec::new();
        if let Some(rx) = &mut d.test_storage_rx {
            while let Ok(event) = rx.try_recv() {
                storage.push(event);
            }
        }
        for event in storage {
            d.on_storage_event(event).unwrap();
        }
        d.sessions.drain_output(32);
        if d
            .server
            .as_ref()
            .is_some_and(|s| s.pending_storage() == 0 && !s.has_work())
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("daemon did not settle");
}

async fn probe(trigger: Trigger, push: Push) {
    // conn.rs logs every send on a Closed connection with its msg_type
    // (22 CLIENT_SESSION, 26 CLIENT_REPLY), plus CLOSE, reset and standby.
    let _ = tracing_subscriber::fmt()
        .with_test_writer()
        .with_ansi(false)
        .with_env_filter("msgr::conn=debug")
        .try_init();
    let (mut d, _, _, mut events) = offline_daemon_loading(vec![]).await;
    settle(&mut d).await;
    assert!(d.is_serving());
    let issuer = auth::service::MonTicketIssuer::new(
        d.msgr.auth().name().clone(),
        d.msgr.auth().key().clone(),
        1,
    );
    d.msgr.auth().set_rotating(issuer.mds_keystore().rotating);

    // 1. Client 42 opens a session over a real msgr1 connection C1.
    let (client, link, mut received, c1) =
        loopback_client(&mut d, &mut events, &issuer, 42).await;
    assert!(link.send(MClientSession::new(SessionOp::REQUEST_OPEN, 0).to_raw(link.features())));
    d.on_msgr_event(next_loopback_event(&mut events).await);
    settle(&mut d).await;
    loop {
        let Event::Message { msg, .. } = next_loopback_event(&mut received).await else {
            continue;
        };
        if msg.msg_type == proto::msg_type::CLIENT_SESSION
            && MClientSession::from_raw(msg).unwrap().op == SessionOp::OPEN
        {
            break;
        }
    }
    assert!(d.sessions.get(42).unwrap().is_open());
    assert_eq!(d.sessions.get(42).unwrap().link.connection_id(), c1.id());

    // 2. For the Reply push: admit one MKDIR on C1 before the trigger. Its safe
    //    reply is released only after the WAL commit.
    if push == Push::Reply {
        let mut mkdir = proto::MClientRequest::new(2, proto::MdsOp::MKDIR);
        mkdir.path = proto::FilePath::new(1, "ur038");
        assert!(link.send(mkdir.to_raw(link.features())));
        d.on_msgr_event(next_loopback_event(&mut events).await);
    }

    // 3. The client socket goes away. The stateful_server policy keeps C1 in
    //    standby: send() still queues (conn.rs:193-210).
    client.shutdown();
    drop(received);
    tokio::time::timeout(Duration::from_secs(3), async {
        while c1.is_open() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("C1 did not enter standby");
    assert!(!c1.is_closed());

    // 4. The peer action.
    let claimed = c1.peer_addr();
    let mut seen = Vec::new();
    let _socket = match trigger {
        Trigger::None => None,
        Trigger::Close => {
            // Reconnect to the C1 session (connect_seq 1, RETRY_SESSION 2,
            // Replace, SEQ), then write the single byte CEPH_MSGR_TAG_CLOSE.
            let (mut s, t) = raw_handshake(d.msgr.my_addr(), claimed, &issuer, 42, 1).await;
            assert_eq!(t, tag::SEQ, "reconnect to the existing session");
            s.write_all(&[tag::CLOSE]).await.unwrap();
            let c1_id = c1.id();
            feed_events(&mut d, &mut events, &mut seen, |seen| {
                seen.iter().any(|e| *e == format!("Closed({c1_id})"))
            })
            .await;
            Some(s)
        }
        Trigger::Reset => {
            // A new session from the same banner address and nonce:
            // connect_seq 0 against C1 with connect_seq 1 (v1.rs:147-155).
            let (s, t) = raw_handshake(d.msgr.my_addr(), claimed, &issuer, 42, 0).await;
            assert_eq!(t, tag::READY, "peer reset gets READY, not SEQ");
            let c1_id = c1.id();
            feed_events(&mut d, &mut events, &mut seen, |seen| {
                seen.iter().any(|e| *e == format!("Reset({c1_id})"))
                    && seen
                        .iter()
                        .any(|e| e.starts_with("Accepted(") && *e != format!("Accepted({c1_id})"))
            })
            .await;
            Some(s)
        }
    };
    let s42 = d.sessions.get(42).unwrap();
    println!(
        "UR-038 {trigger:?}/{push:?}: server events {seen:?}; C1 id {} closed {}; \
         session 42 state {:?} link {}; output_failed {}; check_failure {:?}",
        c1.id(),
        c1.is_closed(),
        s42.state,
        s42.link.connection_id(),
        d.sessions.output_failed(),
        d.check_failure().map_err(|e| e.to_string()),
    );
    assert_eq!(c1.is_closed(), trigger != Trigger::None);
    assert_eq!(
        d.sessions.get(42).unwrap().link.connection_id(),
        c1.id(),
        "the serving session is still bound to C1"
    );
    assert!(d.check_failure().is_ok(), "the trigger alone stops nothing");

    // 5. Exactly one push to session 42.
    println!("UR-038 {trigger:?}/{push:?}: one push to session 42 now");
    match push {
        Push::Stale => {
            d.sessions.get_mut(42).unwrap().last_renew = Instant::now() - Duration::from_secs(61);
            d.on_tick();
        }
        Push::Reply => drive(&mut d).await,
    }
    let failure = d.check_failure().map_err(|e| e.to_string());
    println!(
        "UR-038 {trigger:?}/{push:?} after one push: session 42 state {:?}; \
         rank output_failed {}; server fatal_error {:?}; check_failure {failure:?}",
        d.sessions.get(42).map(|s| s.state),
        d.sessions.output_failed(),
        d.server.as_ref().and_then(Server::fatal_error),
    );
    stop_offline(&d);

    // Correct behaviour: a dead transport of one session is a per-session
    // condition (C++ drops a send on a closed connection). The rank keeps
    // serving all other clients.
    assert!(
        !d.sessions.output_failed(),
        "UR-038 {trigger:?}/{push:?}: one push to the session on the closed C1 latched the \
         rank-wide rank_output_failed flag"
    );
    assert!(
        failure.is_ok(),
        "UR-038 {trigger:?}/{push:?}: the daemon main loop would exit (rank fail-stop): {failure:?}"
    );
}

#[tokio::test]
async fn ur038_control_socket_fault_then_stale_push_keeps_rank_serving() {
    probe(Trigger::None, Push::Stale).await;
}

#[tokio::test]
async fn ur038_control_socket_fault_then_reply_push_keeps_rank_serving() {
    probe(Trigger::None, Push::Reply).await;
}

#[tokio::test]
async fn ur038_peer_close_tag_then_stale_push_keeps_rank_serving() {
    probe(Trigger::Close, Push::Stale).await;
}

#[tokio::test]
async fn ur038_peer_close_tag_then_reply_push_keeps_rank_serving() {
    probe(Trigger::Close, Push::Reply).await;
}

#[tokio::test]
async fn ur038_peer_reset_then_stale_push_keeps_rank_serving() {
    probe(Trigger::Reset, Push::Stale).await;
}

#[tokio::test]
async fn ur038_peer_reset_then_reply_push_keeps_rank_serving() {
    probe(Trigger::Reset, Push::Reply).await;
}
