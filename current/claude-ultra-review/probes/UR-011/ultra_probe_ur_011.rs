//! UR-011 probe (claude-ultra-review, HEAD 57c30b3).
//!
//! An authenticated msgr1 client chooses `ConnShared::out_seq`. An ACK frame
//! (crates/msgr/src/conn.rs:422-428) or the 8-byte acked value of the accept-side SEQ
//! exchange (crates/msgr/src/v1.rs:464-473) reaches `ConnShared::trim_sent`, which adopts any
//! value above `out_seq` when `sent` is empty (conn.rs:337-340). The next queued message runs
//! `st.out_seq += 1` (conn.rs:487) while the writer holds the `ConnShared::st` std mutex. A
//! replacing connect with `connect_seq = u32::MAX` reaches `st.connect_seq = c.connect_seq + 1`
//! (v1.rs:409) under the same mutex. The dev and test profiles keep overflow checks on
//! (Cargo.toml [profile.dev] sets only opt-level), so the task panics with the guard held,
//! the mutex is poisoned, and every later `Connection` accessor panics on `lock().unwrap()`.
//!
//! Each test asserts the CORRECT behaviour: no messenger task panics, and the accessors that
//! the daemon loop calls (`send`, `features`, `peer_global_id`, `seq_state`) still return.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

use auth::service::MonTicketIssuer;
use auth::{AuthContext, AuthName, ClientAuthorizer, CryptoKey};
use bytes::{Bytes, BytesMut};
use denc::{EntityAddr, EntityName, EntityType, RawMessage, UTime, features};
use msgr::wire::{
    ADDR_LEN, BANNER, CEPH_MDSC_PROTOCOL, ConnectMsg, ConnectReply, MsgFooter, MsgHeader, tag,
};
use msgr::{Connection, Event, Messenger};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::timeout;

// Panic recorder. `#[tokio::test]` runs a current-thread runtime, so the messenger's spawned
// reader, writer and accept tasks run on the test's own thread (named after the test).

static PANICS: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

fn install_panic_recorder() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let thread = std::thread::current()
                .name()
                .unwrap_or("<unnamed>")
                .to_string();
            PANICS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((thread, info.to_string().replace('\n', " ")));
            prev(info);
        }));
    });
}

fn panics_here() -> Vec<String> {
    let me = std::thread::current()
        .name()
        .unwrap_or("<unnamed>")
        .to_string();
    PANICS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter(|(t, _)| *t == me)
        .map(|(_, p)| p.clone())
        .collect()
}

fn payload_str(p: &(dyn std::any::Any + Send)) -> String {
    p.downcast_ref::<String>()
        .cloned()
        .or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()))
        .unwrap_or_else(|| "<non-string payload>".into())
}

// Server fixture, as in crates/msgr/src/tests.rs.

struct Fixture {
    issuer: MonTicketIssuer,
    server: Messenger,
    server_events: mpsc::Receiver<Event>,
}

async fn fixture() -> Fixture {
    let _ = tracing_subscriber::fmt()
        .with_test_writer()
        .with_env_filter("info")
        .try_init();
    let mds_name = AuthName::new(EntityType::MDS, "a");
    let mds_key = CryptoKey::generate_aes(UTime::now());
    let issuer = MonTicketIssuer::new(mds_name.clone(), mds_key.clone(), 1);
    let ctx = AuthContext::new(mds_name, mds_key, auth::ENTITY_MON | auth::ENTITY_OSD);
    ctx.set_rotating(issuer.mds_keystore().rotating);
    let (server, server_events) = Messenger::bind(
        EntityName::new(EntityType::MDS, 0),
        "127.0.0.1:0".parse().unwrap(),
        ctx,
    )
    .await
    .unwrap();
    Fixture {
        issuer,
        server,
        server_events,
    }
}

fn client_ctx(issuer: &MonTicketIssuer, id: &str, global_id: u64) -> Arc<AuthContext> {
    let name = AuthName::new(EntityType::CLIENT, id);
    let key = CryptoKey::generate_aes(UTime::now());
    let ctx = AuthContext::new(name.clone(), key.clone(), auth::ENTITY_MDS);
    *ctx.client() = issuer.client_for(name, key, global_id).unwrap();
    ctx
}

async fn accepted(rx: &mut mpsc::Receiver<Event>) -> Connection {
    match timeout(Duration::from_secs(10), rx.recv())
        .await
        .expect("event timeout")
        .expect("channel closed")
    {
        Event::Accepted { conn } => conn,
        e => panic!("expected Accepted, got {e:?}"),
    }
}

// Kernel-like raw msgr1 client (banner and address at once, cephx authorizer with one
// challenge round, SEQ exchange), as RawClient in crates/msgr/src/tests.rs.

struct Raw {
    stream: TcpStream,
    authorizer: ClientAuthorizer,
}

impl Raw {
    async fn connect(server: EntityAddr, ctx: &AuthContext, nonce: u32) -> Raw {
        let mut stream = TcpStream::connect(server.addr.unwrap()).await.unwrap();
        let my_addr = EntityAddr::new(denc::AddrType::LEGACY, "0.0.0.0:0".parse().unwrap(), nonce);
        let mut out = BANNER.to_vec();
        let mut a = BytesMut::new();
        my_addr.encode_legacy(&mut a);
        out.extend_from_slice(&a);
        stream.write_all(&out).await.unwrap();
        let mut b = [0u8; 9 + 2 * ADDR_LEN];
        stream.read_exact(&mut b).await.unwrap();
        assert_eq!(&b[..9], BANNER);
        let authorizer = ctx.build_authorizer(EntityType::MDS).unwrap();
        Raw { stream, authorizer }
    }

    async fn send_connect(&mut self, connect_seq: u32) {
        let bl = self.authorizer.bl.clone();
        let c = ConnectMsg {
            features: features::ALL,
            host_type: 8, // CEPH_ENTITY_TYPE_CLIENT
            global_seq: 1,
            connect_seq,
            protocol_version: CEPH_MDSC_PROTOCOL,
            authorizer_protocol: 2, // CEPH_AUTH_CEPHX
            authorizer_len: bl.len() as u32,
            flags: 0,
        };
        let mut out = c.to_bytes().to_vec();
        out.extend_from_slice(&bl);
        self.stream.write_all(&out).await.unwrap();
    }

    async fn read_reply(&mut self) -> std::io::Result<(ConnectReply, Vec<u8>)> {
        let mut rb = [0u8; ConnectReply::LEN];
        self.stream.read_exact(&mut rb).await?;
        let r = ConnectReply::from_bytes(&rb);
        let mut a = vec![0u8; r.authorizer_len as usize];
        self.stream.read_exact(&mut a).await?;
        Ok((r, a))
    }

    /// Open a session; on SEQ, answer with `acked` as the client's in_seq.
    async fn open(mut self, connect_seq: u32, acked: u64) -> TcpStream {
        self.send_connect(connect_seq).await;
        let (r, a) = self.read_reply().await.unwrap();
        assert_eq!(r.tag, tag::CHALLENGE_AUTHORIZER);
        self.authorizer.add_challenge(&a).unwrap();
        self.send_connect(connect_seq).await;
        let (r, a) = self.read_reply().await.unwrap();
        assert_eq!(r.tag, tag::SEQ, "got {}", tag::name(r.tag));
        self.authorizer.verify_reply(&a).unwrap();
        let _server_in_seq = self.stream.read_u64_le().await.unwrap();
        self.stream.write_all(&acked.to_le_bytes()).await.unwrap();
        self.stream
    }
}

#[derive(Debug, PartialEq)]
enum Frame {
    Msg { seq: u64 },
    Ack(u64),
    Keepalive2Ack,
    Eof,
    Other(u8),
}

async fn read_frame(s: &mut TcpStream) -> Frame {
    let Ok(t) = s.read_u8().await else {
        return Frame::Eof;
    };
    match t {
        tag::MSG => {
            let mut hb = [0u8; MsgHeader::LEN];
            if s.read_exact(&mut hb).await.is_err() {
                return Frame::Eof;
            }
            let h = MsgHeader::from_bytes(&hb);
            let n =
                h.front_len as usize + h.middle_len as usize + h.data_len as usize + MsgFooter::LEN;
            let mut rest = vec![0u8; n];
            if s.read_exact(&mut rest).await.is_err() {
                return Frame::Eof;
            }
            Frame::Msg { seq: h.seq }
        }
        tag::ACK => match s.read_u64_le().await {
            Ok(v) => Frame::Ack(v),
            Err(_) => Frame::Eof,
        },
        tag::KEEPALIVE2_ACK => {
            let mut b = [0u8; 8];
            if s.read_exact(&mut b).await.is_err() {
                return Frame::Eof;
            }
            Frame::Keepalive2Ack
        }
        t => Frame::Other(t),
    }
}

fn ack_frame(seq: u64) -> Vec<u8> {
    let mut b = vec![tag::ACK];
    b.extend_from_slice(&seq.to_le_bytes());
    b
}

/// Ordering barrier. The server reader handles frames in order and starts only after the
/// accept-side SEQ exchange, so its KEEPALIVE2_ACK proves that every earlier frame (and the
/// acked value of the SEQ exchange) was handled.
async fn barrier(s: &mut TcpStream) {
    let mut b = vec![tag::KEEPALIVE2];
    b.extend_from_slice(&7u32.to_le_bytes());
    b.extend_from_slice(&9u32.to_le_bytes());
    s.write_all(&b).await.unwrap();
    loop {
        match timeout(Duration::from_secs(10), read_frame(s))
            .await
            .expect("barrier timeout")
        {
            Frame::Keepalive2Ack => return,
            Frame::Ack(_) => continue,
            f => panic!("barrier: unexpected frame {f:?}"),
        }
    }
}

/// Call one `Connection` accessor; on a panic, return the recorded panic site and message.
fn call<T: std::fmt::Debug>(f: impl FnOnce() -> T) -> String {
    let before = panics_here().len();
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(v) => format!("Ok({v:?})"),
        Err(p) => match panics_here().get(before) {
            Some(site) => format!("PANIC {site}"),
            None => format!("PANIC {}", payload_str(p.as_ref())),
        },
    }
}

/// Print the observations, then assert the correct behaviour.
fn check(case: &str, sconn: &Connection, on_wire: &str) {
    let task_panics = panics_here();
    // The accessors that the daemon loop calls: Session::send -> features() and send()
    // (crates/mds/src/session.rs:197-217, 274-276), peer_global_id() (daemon.rs:1653),
    // peer_addr() for the eviction blocklist, mark_down() on eviction or close.
    let calls = [
        ("seq_state", call(|| sconn.seq_state())),
        ("features", call(|| sconn.features())),
        ("peer_global_id", call(|| sconn.peer_global_id())),
        ("peer_addr", call(|| sconn.peer_addr())),
        (
            "send",
            call(|| sconn.send(RawMessage::new(22, 1, 1, Bytes::from_static(b"next")))),
        ),
        ("mark_down", call(|| sconn.mark_down())),
    ];
    eprintln!("UR-011 [{case}] client socket after the server queued one message: {on_wire}");
    eprintln!("UR-011 [{case}] messenger task panics: {task_panics:?}");
    for (name, r) in &calls {
        eprintln!("UR-011 [{case}] Connection::{name}: {r}");
    }
    let bad: Vec<_> = calls
        .iter()
        .filter(|(_, r)| r.starts_with("PANIC"))
        .collect();
    assert!(
        task_panics.is_empty() && bad.is_empty(),
        "UR-011 [{case}]: a peer-chosen sequence value panicked a messenger task under \
         ConnShared::st and poisoned it.\n  task panics: {task_panics:?}\n  panicking \
         accessors: {} of {}: {:?}",
        bad.len(),
        calls.len(),
        bad.iter().map(|(n, _)| *n).collect::<Vec<_>>()
    );
}

/// Hint scenario. The peer sends ACK u64::MAX on an idle session; then the server queues one
/// message. C++ `ProtocolV1::handle_tag_ack` only trims `sent` and keeps `out_seq`.
#[tokio::test]
async fn ack_u64_max_on_idle_session_then_one_message() {
    install_panic_recorder();
    let mut f = fixture().await;
    let cctx = client_ctx(&f.issuer, "ur011-ack", 5101);
    let mut s = Raw::connect(f.server.my_addr(), &cctx, 501)
        .await
        .open(0, 0)
        .await;
    let sconn = accepted(&mut f.server_events).await;
    barrier(&mut s).await;
    assert_eq!(sconn.seq_state(), (0, 0, 0, 0), "idle session");

    s.write_all(&ack_frame(u64::MAX)).await.unwrap();
    barrier(&mut s).await;
    eprintln!(
        "UR-011 [ack] seq_state (out_seq, in_seq, unacked, queued) after peer ACK u64::MAX: {:?}",
        sconn.seq_state()
    );

    assert!(sconn.send(RawMessage::new(22, 1, 1, Bytes::from_static(b"reply"))));
    let on_wire = timeout(Duration::from_secs(5), read_frame(&mut s)).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    check("ack", &sconn, &format!("{on_wire:?}"));
}

/// Variant. The peer answers the accept-side SEQ exchange with acked = u64::MAX
/// (v1.rs:464-473). C++ `discard_requeued_up_to` also returns the peer value when nothing is
/// requeued (ProtocolV1.cc:1241-1247), but its `++out_seq` wraps.
#[tokio::test]
async fn seq_handshake_acked_u64_max_then_one_message() {
    install_panic_recorder();
    let mut f = fixture().await;
    let cctx = client_ctx(&f.issuer, "ur011-seq", 5102);
    let mut s = Raw::connect(f.server.my_addr(), &cctx, 502)
        .await
        .open(0, u64::MAX)
        .await;
    let sconn = accepted(&mut f.server_events).await;
    barrier(&mut s).await;
    eprintln!(
        "UR-011 [seq-handshake] seq_state after SEQ acked u64::MAX: {:?}",
        sconn.seq_state()
    );

    assert!(sconn.send(RawMessage::new(22, 1, 1, Bytes::from_static(b"reply"))));
    let on_wire = timeout(Duration::from_secs(5), read_frame(&mut s)).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    check("seq-handshake", &sconn, &format!("{on_wire:?}"));
}

/// Variant. A second socket with the same banner address and nonce and connect_seq = u32::MAX
/// gets Decision::Replace (connect_seq above the session's 1). accept() then runs
/// `st.connect_seq = c.connect_seq + 1` under the session's mutex (v1.rs:406-409). C++
/// `ProtocolV1::open` does the same on a __u32 and wraps (ProtocolV1.cc:2496).
#[tokio::test]
async fn reconnect_with_connect_seq_u32_max() {
    install_panic_recorder();
    let mut f = fixture().await;
    let cctx = client_ctx(&f.issuer, "ur011-cseq", 5103);
    let server = f.server.my_addr();
    let mut s1 = Raw::connect(server, &cctx, 503).await.open(0, 0).await;
    let sconn = accepted(&mut f.server_events).await;
    barrier(&mut s1).await;

    let mut rc = Raw::connect(server, &cctx, 503).await;
    rc.send_connect(u32::MAX).await;
    let (r, a) = rc.read_reply().await.unwrap();
    assert_eq!(r.tag, tag::CHALLENGE_AUTHORIZER);
    rc.authorizer.add_challenge(&a).unwrap();
    rc.send_connect(u32::MAX).await;
    let reply = timeout(Duration::from_secs(5), rc.read_reply()).await;
    let on_wire = match &reply {
        Ok(Ok((r, _))) => format!(
            "connect reply tag {} connect_seq {}",
            tag::name(r.tag),
            r.connect_seq
        ),
        Ok(Err(e)) => format!("connect reply read failed: {e}"),
        Err(_) => "connect reply timeout".to_string(),
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    check("connect_seq", &sconn, &on_wire);
    drop(s1);
}
