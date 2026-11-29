//! Probe for review issue UR-012 (crates/msgr/src/v1.rs:405-490, messenger.rs:219-228).
//!
//! `accept()` sets `Phase::Connecting` right after `decide()` (and, on Replace, bumps the
//! socket generation). It then awaits the final reply write, the `Accepted` event and, with
//! `RECONNECT_SEQ`, the peer's le64 acknowledged sequence. The listener runs `accept()` under
//! `tokio::time::timeout(handshake_timeout)`. When that timeout cancels the future in one of
//! these awaits, nothing calls `fault()`. The registered session stays in `Connecting` with no
//! tasks, and `decide()` (v1.rs:125-131) answers `RETRY_GLOBAL` to every later connect from
//! the same address and nonce.
//!
//! Server: `Messenger::bind` for an MDS, the configuration the daemon uses
//! (`MsgrConfig::for_entity`: clients under `Policy::stateful_server`, 30 s handshake
//! timeout). Client: a hand-driven kernel-like msgr1 client. Time is paused only while the
//! client stalls, so the 30 s deadline expires at once. All socket I/O runs on real time,
//! because paused time auto-advances whenever the runtime waits for I/O.
//!
//! Expected behaviour (C++ `ProtocolV1::fault` clears `replacing` and puts a server session
//! in STANDBY; `AsyncConnection::tick` faults a connection that is not ready after
//! `ms_connection_ready_timeout`, 10 s): a kernel-like reconnect from the same address
//! reattaches with `SEQ` or `READY`. The tests assert that behaviour.

use std::sync::Arc;
use std::time::Duration;

use auth::service::MonTicketIssuer;
use auth::{AuthContext, AuthName, ClientAuthorizer, CryptoKey};
use bytes::{Bytes, BytesMut};
use denc::{AddrType, EntityAddr, EntityName, EntityType, RawMessage, UTime, features};
use msgr::wire::{ADDR_LEN, BANNER, CEPH_MDSC_PROTOCOL, ConnectMsg, ConnectReply, tag};
use msgr::{Event, Messenger};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::timeout;

/// `handshake_timeout` of `MsgrConfig::for_entity` (crates/msgr/src/lib.rs:155).
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
/// Address nonce of the probe client (one `ceph_client` instance).
const NONCE: u32 = 77;
/// Session replies that the kernel-like client follows on one socket before the probe stops.
const MAX_REPLIES: usize = 8;

struct Mds {
    issuer: MonTicketIssuer,
    msgr: Messenger,
    events: mpsc::Receiver<Event>,
}

/// An MDS messenger with the daemon's configuration (`Messenger::bind`, as
/// crates/mds/src/daemon.rs does).
async fn mds() -> Mds {
    let _ = tracing_subscriber::fmt()
        .with_test_writer()
        .with_env_filter("info")
        .try_init();
    let name = AuthName::new(EntityType::MDS, "a");
    let key = CryptoKey::generate_aes(UTime::now());
    let issuer = MonTicketIssuer::new(name.clone(), key.clone(), 1);
    let ctx = AuthContext::new(name, key, auth::ENTITY_MON | auth::ENTITY_OSD);
    ctx.set_rotating(issuer.mds_keystore().rotating);
    let (msgr, events) = Messenger::bind(
        EntityName::new(EntityType::MDS, 0),
        "127.0.0.1:0".parse().unwrap(),
        ctx,
    )
    .await
    .unwrap();
    assert_eq!(msgr.config().handshake_timeout, HANDSHAKE_TIMEOUT);
    Mds {
        issuer,
        msgr,
        events,
    }
}

async fn next_event(rx: &mut mpsc::Receiver<Event>) -> Event {
    timeout(Duration::from_secs(10), rx.recv())
        .await
        .expect("event timeout")
        .expect("event channel closed")
}

async fn wait_until(f: impl Fn() -> bool, what: &str) {
    for _ in 0..500 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for {what}");
}

/// A kernel-like client instance: one address nonce and one global_seq counter
/// (`ceph_get_global_seq`) for all its sockets. Client behaviour of net/ceph/messenger_v1.c
/// `prepare_write_connect` and `process_connect`: a fresh global_seq for every connect
/// message, the CEPHX_V2 challenge round, and an immediate resend on `RETRY_GLOBAL` (global_seq
/// raised above the server's) and on `RETRY_SESSION` (its connect_seq adopted).
struct Kernel {
    server: EntityAddr,
    ctx: Arc<AuthContext>,
    global_seq: u32,
    /// (global_seq we sent, global_seq the server answered) of the last `RETRY_GLOBAL`.
    last_retry_global: Option<(u32, u32)>,
}

/// One socket of that client, after the banner exchange.
struct Sock {
    stream: TcpStream,
    authorizer: ClientAuthorizer,
}

impl Kernel {
    fn new(mds: &Mds, global_id: u64) -> Kernel {
        let name = AuthName::new(EntityType::CLIENT, "k");
        let key = CryptoKey::generate_aes(UTime::now());
        let ctx = AuthContext::new(name.clone(), key.clone(), auth::ENTITY_MDS);
        *ctx.client() = mds.issuer.client_for(name, key, global_id).unwrap();
        Kernel {
            server: mds.msgr.my_addr(),
            ctx,
            global_seq: 0,
            last_retry_global: None,
        }
    }

    async fn socket(&self) -> Sock {
        let mut stream = TcpStream::connect(self.server.addr.unwrap()).await.unwrap();
        // Banner and our address (blank IP, port 0, NONCE) at once, then the server's banner.
        let me = EntityAddr::new(AddrType::LEGACY, "0.0.0.0:0".parse().unwrap(), NONCE);
        let mut out = BANNER.to_vec();
        let mut a = BytesMut::new();
        me.encode_legacy(&mut a);
        out.extend_from_slice(&a);
        stream.write_all(&out).await.unwrap();
        let mut b = [0u8; 9 + 2 * ADDR_LEN];
        stream.read_exact(&mut b).await.unwrap();
        assert_eq!(&b[..9], BANNER);
        Sock {
            stream,
            authorizer: self.ctx.build_authorizer(EntityType::MDS).unwrap(),
        }
    }

    async fn send_connect(&mut self, s: &mut Sock, connect_seq: u32) {
        self.global_seq += 1;
        let bl = s.authorizer.bl.clone();
        let c = ConnectMsg {
            features: features::ALL,
            host_type: u32::from(EntityType::CLIENT.0),
            global_seq: self.global_seq,
            connect_seq,
            protocol_version: CEPH_MDSC_PROTOCOL,
            authorizer_protocol: auth::AUTH_CEPHX,
            authorizer_len: bl.len() as u32,
            flags: 0,
        };
        let mut out = c.to_bytes().to_vec();
        out.extend_from_slice(&bl);
        s.stream.write_all(&out).await.unwrap();
    }

    /// Send connect messages with `connect_seq` and follow the session replies, until `SEQ`,
    /// `READY`, another final tag, or `max` session replies. Returns the session reply tags.
    /// After `SEQ` the server's le64 in_seq is still unread.
    async fn negotiate(
        &mut self,
        s: &mut Sock,
        mut connect_seq: u32,
        max: usize,
    ) -> Vec<&'static str> {
        let mut tags = Vec::new();
        loop {
            self.send_connect(s, connect_seq).await;
            let r = read_reply(s).await;
            match r.tag {
                tag::CHALLENGE_AUTHORIZER => continue,
                tag::RETRY_GLOBAL => {
                    self.last_retry_global = Some((self.global_seq, r.global_seq));
                    self.global_seq = self.global_seq.max(r.global_seq);
                }
                tag::RETRY_SESSION => connect_seq = r.connect_seq,
                t => {
                    tags.push(tag::name(t));
                    return tags;
                }
            }
            tags.push(tag::name(r.tag));
            if tags.len() == max {
                return tags;
            }
        }
    }
}

/// Read one connect reply with its authorizer reply; take a challenge into the authorizer.
async fn read_reply(s: &mut Sock) -> ConnectReply {
    let mut rb = [0u8; ConnectReply::LEN];
    timeout(Duration::from_secs(10), s.stream.read_exact(&mut rb))
        .await
        .expect("connect reply timeout")
        .unwrap();
    let r = ConnectReply::from_bytes(&rb);
    let mut a = vec![0u8; r.authorizer_len as usize];
    s.stream.read_exact(&mut a).await.unwrap();
    if r.tag == tag::CHALLENGE_AUTHORIZER {
        s.authorizer.add_challenge(&a).unwrap();
    }
    r
}

/// Let the listener's handshake timeout cancel the stalled `accept()`. Time is paused only
/// here: the paused sleep auto-advances through the 30 s deadline at once. Then the probe
/// waits until the server drops its end of the stalled socket (EOF after unread bytes).
async fn expire_handshake(stalled: &mut Sock) {
    tokio::time::pause();
    tokio::time::sleep(HANDSHAKE_TIMEOUT + Duration::from_secs(1)).await;
    tokio::time::resume();
    let mut rest = Vec::new();
    let closed = timeout(
        Duration::from_secs(10),
        stalled.stream.read_to_end(&mut rest),
    )
    .await;
    assert!(
        closed.is_ok(),
        "the handshake timeout did not drop the stalled accept()"
    );
}

/// Replace path, the scenario of finding U02-01: a reconnect to an existing session is
/// cancelled while `accept()` waits for the client's le64 acknowledged sequence (v1.rs:465).
#[tokio::test]
async fn ur012_replace_cancelled_in_seq_read_latches_session() {
    let mut mds = mds().await;
    let mut k = Kernel::new(&mds, 4200);

    // 1. A session opens (connect_seq 0 -> SEQ). The client acknowledges in_seq 0.
    let mut s = k.socket().await;
    assert_eq!(k.negotiate(&mut s, 0, MAX_REPLIES).await, ["SEQ"]);
    s.stream.read_u64_le().await.unwrap();
    s.stream.write_all(&0u64.to_le_bytes()).await.unwrap();
    let Event::Accepted { conn: sconn } = next_event(&mut mds.events).await else {
        panic!("expected Accepted")
    };
    wait_until(|| sconn.is_open(), "the session to open").await;

    // 2. The socket breaks. The lossless server session goes to standby.
    drop(s);
    wait_until(|| !sconn.is_open(), "the session to leave Open").await;

    // 3. The kernel reconnects: connect_seq 1 -> RETRY_SESSION 2 -> connect_seq 2 -> SEQ 3.
    //    decide() chose Replace. accept() ran bump_gen, set Phase::Connecting, wrote SEQ and
    //    emitted Accepted. The client reads SEQ and the server's in_seq. Then the path
    //    black-holes: the client's le64 acknowledged sequence never arrives (no FIN, no RST).
    let mut stalled = k.socket().await;
    assert_eq!(
        k.negotiate(&mut stalled, 1, MAX_REPLIES).await,
        ["RETRY_SESSION", "SEQ"]
    );
    stalled.stream.read_u64_le().await.unwrap();
    let Event::Accepted { conn } = next_event(&mut mds.events).await else {
        panic!("expected Accepted")
    };
    assert_eq!(conn, sconn, "Replace reattaches the same session");

    // 4. The 30 s handshake timeout cancels accept() in read_array::<8>.
    expire_handshake(&mut stalled).await;
    drop(stalled);

    // 5. The network heals. The kernel holds connect_seq 3 (process_connect increments it on
    //    SEQ) and reconnects from the same address and nonce. Then it tries connect_seq 0.
    let mut s = k.socket().await;
    let reconnect = k.negotiate(&mut s, 3, MAX_REPLIES).await;
    drop(s);
    let mut s = k.socket().await;
    let reset = k.negotiate(&mut s, 0, 1).await;
    drop(s);

    // 6. Ten more minutes change nothing: no timer clears the state.
    let queued = sconn.send(RawMessage::new(23, 1, 1, Bytes::from_static(b"cap")));
    tokio::time::pause();
    tokio::time::sleep(Duration::from_secs(600)).await;
    tokio::time::resume();
    let mut s = k.socket().await;
    let later = k.negotiate(&mut s, 3, MAX_REPLIES).await;
    drop(s);

    let report = format!(
        "replies to connect_seq 3: {reconnect:?}; to connect_seq 0: {reset:?}; to \
         connect_seq 3 ten minutes later: {later:?}; server session is_open={} is_closed={}, \
         send() accepted={queued}, (out_seq, in_seq, unacked, queued)={:?}; last RETRY_GLOBAL \
         (global_seq sent, global_seq answered)={:?}",
        sconn.is_open(),
        sconn.is_closed(),
        sconn.seq_state(),
        k.last_retry_global
    );
    eprintln!("UR-012 replace path: {report}");
    assert!(
        matches!(reconnect.last(), Some(&("SEQ" | "READY"))),
        "UR-012: a timed-out accept() left the session latched; {report}"
    );
}

/// New path (trace-lens correction (a) of U02-01): the first session of a client is
/// cancelled after `decide()` registered it. The client never read the final reply.
#[tokio::test]
async fn ur012_new_cancelled_first_accept_latches_peer() {
    let mut mds = mds().await;
    let mut k = Kernel::new(&mds, 4201);

    // 1. First connect: CHALLENGE, then connect_seq 0 again. decide() -> New. accept()
    //    registers the session in Phase::Connecting, writes SEQ and emits Accepted, then waits
    //    for the le64 acknowledged sequence. The client stops before it reads the final reply.
    let mut stalled = k.socket().await;
    k.send_connect(&mut stalled, 0).await;
    assert_eq!(
        tag::name(read_reply(&mut stalled).await.tag),
        "CHALLENGE_AUTHORIZER"
    );
    k.send_connect(&mut stalled, 0).await;
    let Event::Accepted { conn: sconn } = next_event(&mut mds.events).await else {
        panic!("expected Accepted")
    };

    // 2. The 30 s handshake timeout cancels accept().
    expire_handshake(&mut stalled).await;
    drop(stalled);

    // 3. The client never saw SEQ, so it reconnects with connect_seq 0.
    let mut s = k.socket().await;
    let reconnect = k.negotiate(&mut s, 0, MAX_REPLIES).await;
    drop(s);

    let report = format!(
        "replies to connect_seq 0: {reconnect:?}; server session is_open={} is_closed={}; \
         last RETRY_GLOBAL (global_seq sent, global_seq answered)={:?}",
        sconn.is_open(),
        sconn.is_closed(),
        k.last_retry_global
    );
    eprintln!("UR-012 new path: {report}");
    assert!(
        matches!(reconnect.last(), Some(&("SEQ" | "READY"))),
        "UR-012: a timed-out first accept() latched the peer address; {report}"
    );
}

/// Control for the replace-path probe: the same steps, but the client sends its le64
/// acknowledged sequence, so `accept()` reaches `start_io`. The socket breaks after the
/// handshake and 31 s of paused time pass. The kernel-like reconnect then reattaches. This
/// shows that the probe client, the time control and the expectation are sound at HEAD.
#[tokio::test]
async fn ur012_control_completed_reconnect_reattaches() {
    let mut mds = mds().await;
    let mut k = Kernel::new(&mds, 4202);

    // 1. Open (connect_seq 0 -> SEQ 1).
    let mut s = k.socket().await;
    assert_eq!(k.negotiate(&mut s, 0, MAX_REPLIES).await, ["SEQ"]);
    s.stream.read_u64_le().await.unwrap();
    s.stream.write_all(&0u64.to_le_bytes()).await.unwrap();
    let Event::Accepted { conn: sconn } = next_event(&mut mds.events).await else {
        panic!("expected Accepted")
    };
    wait_until(|| sconn.is_open(), "the session to open").await;
    drop(s);
    wait_until(|| !sconn.is_open(), "the session to leave Open").await;

    // 2. Reconnect (connect_seq 1 -> RETRY_SESSION 2 -> SEQ 3) and complete the SEQ exchange.
    let mut s = k.socket().await;
    assert_eq!(
        k.negotiate(&mut s, 1, MAX_REPLIES).await,
        ["RETRY_SESSION", "SEQ"]
    );
    s.stream.read_u64_le().await.unwrap();
    s.stream.write_all(&0u64.to_le_bytes()).await.unwrap();
    let Event::Accepted { conn } = next_event(&mut mds.events).await else {
        panic!("expected Accepted")
    };
    assert_eq!(conn, sconn);
    wait_until(|| sconn.is_open(), "the session to reopen").await;

    // 3. The socket breaks, then the same 31 s of paused time pass.
    drop(s);
    wait_until(|| !sconn.is_open(), "the session to leave Open").await;
    tokio::time::pause();
    tokio::time::sleep(HANDSHAKE_TIMEOUT + Duration::from_secs(1)).await;
    tokio::time::resume();

    // 4. The kernel reconnects with connect_seq 3: RETRY_SESSION 4, then SEQ.
    let mut s = k.socket().await;
    let reconnect = k.negotiate(&mut s, 3, MAX_REPLIES).await;
    eprintln!("UR-012 control: replies to connect_seq 3: {reconnect:?}");
    assert_eq!(reconnect, ["RETRY_SESSION", "SEQ"]);
    s.stream.read_u64_le().await.unwrap();
    s.stream.write_all(&0u64.to_le_bytes()).await.unwrap();
    let Event::Accepted { conn } = next_event(&mut mds.events).await else {
        panic!("expected Accepted")
    };
    assert_eq!(conn, sconn, "same session after the reconnect");
    wait_until(|| sconn.is_open(), "the session to reopen").await;
}
