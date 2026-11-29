//! UR-014 probe (claude-ultra-review, HEAD 57c30b3): msgr1 `accept` trusts the address that
//! the client claims in its banner.
//!
//! `accept()` gets the TCP peer address (`sock_peer`, `crates/msgr/src/v1.rs:235`) and echoes
//! it in the server banner (`v1.rs:243-247`). It replaces the claimed address only when the
//! claimed IP is blank (`v1.rs:258-263`). It stores the claim as the session address
//! (`v1.rs:411`), and `Connection::peer_addr()` returns it (`crates/msgr/src/lib.rs:252-254`).
//! The daemon copies `peer_addr()` into `Session.addr` (`crates/mds/src/session.rs:608`),
//! evaluates `network` grants against it (`crates/mds/src/server/runtime.rs:1964-1966`) and
//! fences it on eviction (`crates/mds/src/daemon.rs:1496-1499`).
//!
//! The fixture mirrors the daemon: an MDS-type messenger from `Messenger::bind` (clients get
//! `Policy::stateful_server(0)`) with the caps validator of `crates/mds/src/daemon.rs:189`.
//! cephx tickets come from the in-memory `MonTicketIssuer`. The client is a hand-driven,
//! kernel-like msgr1 client: banner and address in one write, a cephx authorizer with one
//! CEPHX_V2 challenge round, then the `SEQ` exchange.
//!
//! Offline: the server binds 127.0.0.1 port 0, and the client connects from 127.0.0.1.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use auth::service::MonTicketIssuer;
use auth::{AuthContext, AuthName, CryptoKey};
use bytes::{Bytes, BytesMut};
use denc::{AddrType, EntityAddr, EntityName, EntityType, UTime, features};
use msgr::wire::{ADDR_LEN, BANNER, CEPH_MDSC_PROTOCOL, ConnectMsg, ConnectReply, tag};
use msgr::{Connection, Event, Messenger};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::timeout;

/// `CEPH_ENTITY_TYPE_CLIENT` in `ceph_msg_connect.host_type`.
const HOST_TYPE_CLIENT: u32 = 8;
/// `CEPH_AUTH_CEPHX`.
const AUTH_CEPHX: u32 = 2;
/// Upper bound for each handshake step of the test client.
const STEP: Duration = Duration::from_secs(10);

struct Fixture {
    issuer: MonTicketIssuer,
    server: Messenger,
    events: mpsc::Receiver<Event>,
}

async fn fixture() -> Fixture {
    let _ = tracing_subscriber::fmt()
        .with_test_writer()
        .with_env_filter("msgr=debug")
        .try_init();
    let mds_name = AuthName::new(EntityType::MDS, "a");
    let mds_key = CryptoKey::generate_aes(UTime::now());
    let issuer = MonTicketIssuer::new(mds_name.clone(), mds_key.clone(), 1);
    let ctx = AuthContext::new(mds_name, mds_key, auth::ENTITY_MON | auth::ENTITY_OSD);
    ctx.set_rotating(issuer.mds_keystore().rotating);
    let (server, events) = Messenger::bind(
        EntityName::new(EntityType::MDS, -1),
        "127.0.0.1:0".parse().unwrap(),
        ctx,
    )
    .await
    .unwrap();
    // The daemon's validator (crates/mds/src/daemon.rs:189).
    server.set_caps_validator(|v| v.caps.allow_all || v.caps.cap_string().is_some());
    Fixture {
        issuer,
        server,
        events,
    }
}

fn client_ctx(issuer: &MonTicketIssuer, id: &str, global_id: u64) -> Arc<AuthContext> {
    let name = AuthName::new(EntityType::CLIENT, id);
    let key = CryptoKey::generate_aes(UTime::now());
    let ctx = AuthContext::new(name.clone(), key.clone(), auth::ENTITY_MDS);
    *ctx.client() = issuer.client_for(name, key, global_id).unwrap();
    ctx
}

enum Outcome {
    /// The server accepted the session and raised `Event::Accepted`. `tcp_peer` is the client
    /// socket address that the server echoed in its banner. `_sock` keeps the socket open.
    Accepted {
        conn: Connection,
        tcp_peer: SocketAddr,
        _sock: TcpStream,
    },
    /// The server refused: a reply tag other than SEQ or READY, a closed socket or no reply.
    Refused(String),
}

async fn step<T>(
    what: &str,
    f: impl Future<Output = std::io::Result<T>>,
) -> Result<T, String> {
    match timeout(STEP, f).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(format!("{what}: {e}")),
        Err(_) => Err(format!("{what}: no answer within {STEP:?}")),
    }
}

/// Connect from 127.0.0.1 and claim `claimed` as the client address in the banner.
async fn connect_claiming(f: &mut Fixture, client: &AuthContext, claimed: EntityAddr) -> Outcome {
    match handshake(f, client, claimed).await {
        Ok(o) => o,
        Err(why) => Outcome::Refused(why),
    }
}

async fn handshake(
    f: &mut Fixture,
    client: &AuthContext,
    claimed: EntityAddr,
) -> Result<Outcome, String> {
    let server = f.server.my_addr();
    let mut s = TcpStream::connect(server.addr.unwrap()).await.unwrap();
    let local = s.local_addr().unwrap();

    // Banner and claimed address in one write, as the kernel does.
    let mut out = BANNER.to_vec();
    let mut a = BytesMut::new();
    claimed.encode_legacy(&mut a);
    out.extend_from_slice(&a);
    step("banner write", s.write_all(&out)).await?;
    let mut b = [0u8; 9 + 2 * ADDR_LEN];
    step("banner read", s.read_exact(&mut b)).await?;
    assert_eq!(&b[..9], BANNER);
    // The server banner carries the server address, then the client address as the server
    // sees it on the socket.
    let echoed = EntityAddr::decode_legacy(&mut Bytes::copy_from_slice(&b[9 + ADDR_LEN..]))
        .unwrap()
        .addr
        .unwrap();
    assert_eq!(echoed, local, "accept() holds the TCP peer address");

    let mut authz = client.build_authorizer(EntityType::MDS).unwrap();
    for round in 0..2 {
        let c = ConnectMsg {
            features: features::ALL,
            host_type: HOST_TYPE_CLIENT,
            global_seq: 1,
            connect_seq: 0,
            protocol_version: CEPH_MDSC_PROTOCOL,
            authorizer_protocol: AUTH_CEPHX,
            authorizer_len: authz.bl.len() as u32,
            flags: 0,
        };
        let mut out = c.to_bytes().to_vec();
        out.extend_from_slice(&authz.bl);
        step("connect write", s.write_all(&out)).await?;
        let mut rb = [0u8; ConnectReply::LEN];
        step("connect reply read", s.read_exact(&mut rb)).await?;
        let r = ConnectReply::from_bytes(&rb);
        let mut payload = vec![0u8; r.authorizer_len as usize];
        step("connect reply payload read", s.read_exact(&mut payload)).await?;
        match r.tag {
            tag::CHALLENGE_AUTHORIZER if round == 0 => authz.add_challenge(&payload).unwrap(),
            tag::SEQ | tag::READY => {
                authz.verify_reply(&payload).unwrap();
                if r.tag == tag::SEQ {
                    let _server_in_seq = step("in_seq read", s.read_u64_le()).await?;
                    step("acked seq write", s.write_all(&0u64.to_le_bytes())).await?;
                }
                loop {
                    let ev = timeout(STEP, f.events.recv())
                        .await
                        .map_err(|_| "no Accepted event".to_string())?
                        .ok_or("event channel closed")?;
                    if let Event::Accepted { conn } = ev {
                        return Ok(Outcome::Accepted {
                            conn,
                            tcp_peer: echoed,
                            _sock: s,
                        });
                    }
                }
            }
            t => return Ok(Outcome::Refused(format!("reply tag {}", tag::name(t)))),
        }
    }
    Ok(Outcome::Refused("no final reply after the challenge round".into()))
}

/// Control. A blank claimed IP becomes the TCP peer IP (`v1.rs:258-263`). This proves that
/// the test client completes the production handshake and that `accept()` knows the TCP peer.
/// Passes at HEAD.
#[tokio::test]
async fn ur014_control_blank_claim_becomes_socket_ip() {
    let mut f = fixture().await;
    let client = client_ctx(&f.issuer, "tenant-b", 4300);
    let blank = EntityAddr::new(AddrType::LEGACY, "0.0.0.0:0".parse().unwrap(), 77);
    let Outcome::Accepted { conn, tcp_peer, .. } = connect_claiming(&mut f, &client, blank).await
    else {
        panic!("control: the handshake with a blank claimed IP was refused");
    };
    let got = conn.peer_addr();
    eprintln!("UR-014 control: claimed {blank}, TCP peer {tcp_peer}, peer_addr() {got}");
    assert_eq!(got.addr.map(|a| a.ip()), Some(tcp_peer.ip()));
    assert_eq!(got.nonce, 77);
    assert_eq!(conn.peer_auth_name().unwrap().to_string(), "client.tenant-b");
}

/// Probe. The client claims `v1:10.9.9.9:0/0` (a foreign IP, port 0, nonce 0: the whole-IP
/// form of an OSDMap blocklist entry, `crates/osdc/src/osdmap.rs:1052-1057`) over a
/// 127.0.0.1 socket. Correct behaviour: the server refuses the connection, or
/// `Connection::peer_addr()` reports the IP of the TCP peer.
#[tokio::test]
async fn ur014_foreign_claimed_ip_with_nonce_zero_is_not_trusted() {
    let mut f = fixture().await;
    let client = client_ctx(&f.issuer, "tenant-b", 4300);
    let claimed = EntityAddr::new(AddrType::LEGACY, "10.9.9.9:0".parse().unwrap(), 0);
    match connect_claiming(&mut f, &client, claimed).await {
        Outcome::Refused(why) => eprintln!("UR-014 probe: claim {claimed} refused ({why})"),
        Outcome::Accepted { conn, tcp_peer, .. } => {
            let got = conn.peer_addr();
            eprintln!(
                "UR-014 probe: claimed {claimed}, TCP peer {tcp_peer}, peer_addr() {got}, \
                 authenticated as {} global_id {}",
                conn.peer_auth_name().unwrap(),
                conn.peer_global_id()
            );
            assert_eq!(
                got.addr.map(|a| a.ip()),
                Some(tcp_peer.ip()),
                "UR-014: the server accepted the banner claim {claimed} from TCP peer \
                 {tcp_peer}; Connection::peer_addr() reports {got} (nonce {}). The daemon \
                 copies it into Session.addr, checks `network` grants against it and fences \
                 it on eviction",
                got.nonce
            );
        }
    }
}

/// Probe. The client claims the server's own address. Correct behaviour: the server refuses
/// the connection; no client session can have the MDS entity address. At HEAD, an eviction
/// of this session fences the MDS's own address, and `check_blocklists`
/// (`crates/mds/src/daemon.rs:1107-1119`) then stops the daemon.
#[tokio::test]
async fn ur014_claim_of_the_server_address_is_refused() {
    let mut f = fixture().await;
    let client = client_ctx(&f.issuer, "tenant-b", 4300);
    let claimed = f.server.my_addr();
    match connect_claiming(&mut f, &client, claimed).await {
        Outcome::Refused(why) => eprintln!("UR-014 own-address probe: refused ({why})"),
        Outcome::Accepted { conn, tcp_peer, .. } => {
            let got = conn.peer_addr();
            eprintln!(
                "UR-014 own-address probe: server {}, TCP peer {tcp_peer}, client \
                 peer_addr() {got}",
                f.server.my_addr()
            );
            assert_ne!(
                got,
                f.server.my_addr(),
                "UR-014: the server accepted a client session whose address is the server's \
                 own address {got}"
            );
        }
    }
}
