//! UR-014 probe (claude-ultra-review, HEAD 57c30b3), daemon side: a `network` grant is
//! evaluated against the IP that the client claimed in its msgr1 banner, not against the
//! TCP peer.
//!
//! Chain under test, all production code except the test client:
//! - msgr `accept()` keeps the claimed address (`crates/msgr/src/v1.rs:258-263`, `:411`).
//! - `impl ClientLink for msgr::Connection` forwards `peer_addr()` (`session.rs:206-208`).
//! - `SessionMap::install_silent` -> `new_funnel` copies it into `Session.addr`
//!   (`session.rs:569-586`, `:607-608`).
//! - The production request check passes `addr_of(&Session.addr)` to `request_allowed`
//!   (`server/runtime.rs:1964-1966`), which hands it unchanged to `auth_caps::allows`
//!   (`server.rs:998-1070`).
//!
//! Offline: the msgr server binds 127.0.0.1 port 0; the test client connects from 127.0.0.1.

use std::net::SocketAddr;
use std::time::Duration;

use auth::service::MonTicketIssuer;
use auth::{AuthContext, AuthName, CryptoKey};
use bytes::{Bytes, BytesMut};
use denc::{AddrType, EntityAddr, EntityName, EntityType, UTime, features};
use msgr::wire::{ADDR_LEN, BANNER, CEPH_MDSC_PROTOCOL, ConnectMsg, ConnectReply, tag};
use msgr::{Connection, Event, Messenger};
use proto::{MClientSession, SessionOp};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

use crate::auth_caps::{GrantSet, MAY_READ, addr_of, allows};
use crate::session::SessionMap;

const STEP: Duration = Duration::from_secs(10);

/// Kernel-like msgr1 client: banner plus `claimed`, cephx authorizer with one CEPHX_V2
/// challenge round, `SEQ` exchange. Returns the server-side connection and the client's TCP
/// address, or `Err` when the server refuses.
async fn connect_claiming(
    server: &Messenger,
    events: &mut tokio::sync::mpsc::Receiver<Event>,
    client: &AuthContext,
    claimed: EntityAddr,
) -> Result<(Connection, SocketAddr, TcpStream), String> {
    async fn io<T>(what: &str, f: impl Future<Output = std::io::Result<T>>) -> Result<T, String> {
        match timeout(STEP, f).await {
            Ok(Ok(v)) => Ok(v),
            Ok(Err(e)) => Err(format!("{what}: {e}")),
            Err(_) => Err(format!("{what}: no answer")),
        }
    }
    let mut s = TcpStream::connect(server.my_addr().addr.unwrap())
        .await
        .unwrap();
    let local = s.local_addr().unwrap();
    let mut out = BANNER.to_vec();
    let mut a = BytesMut::new();
    claimed.encode_legacy(&mut a);
    out.extend_from_slice(&a);
    io("banner write", s.write_all(&out)).await?;
    let mut b = [0u8; 9 + 2 * ADDR_LEN];
    io("banner read", s.read_exact(&mut b)).await?;
    let echoed = EntityAddr::decode_legacy(&mut Bytes::copy_from_slice(&b[9 + ADDR_LEN..]))
        .unwrap()
        .addr
        .unwrap();
    assert_eq!(echoed, local, "accept() holds the TCP peer address");
    let mut authz = client.build_authorizer(EntityType::MDS).unwrap();
    for round in 0..2 {
        let c = ConnectMsg {
            features: features::ALL,
            host_type: 8,
            global_seq: 1,
            connect_seq: 0,
            protocol_version: CEPH_MDSC_PROTOCOL,
            authorizer_protocol: 2,
            authorizer_len: authz.bl.len() as u32,
            flags: 0,
        };
        let mut out = c.to_bytes().to_vec();
        out.extend_from_slice(&authz.bl);
        io("connect write", s.write_all(&out)).await?;
        let mut rb = [0u8; ConnectReply::LEN];
        io("connect reply read", s.read_exact(&mut rb)).await?;
        let r = ConnectReply::from_bytes(&rb);
        let mut payload = vec![0u8; r.authorizer_len as usize];
        io("connect reply payload read", s.read_exact(&mut payload)).await?;
        match r.tag {
            tag::CHALLENGE_AUTHORIZER if round == 0 => authz.add_challenge(&payload).unwrap(),
            tag::SEQ | tag::READY => {
                authz.verify_reply(&payload).unwrap();
                if r.tag == tag::SEQ {
                    io("in_seq read", s.read_u64_le()).await?;
                    io("acked seq write", s.write_all(&0u64.to_le_bytes())).await?;
                }
                loop {
                    let ev = timeout(STEP, events.recv())
                        .await
                        .map_err(|_| "no Accepted event".to_string())?
                        .ok_or("event channel closed")?;
                    if let Event::Accepted { conn } = ev {
                        return Ok((conn, echoed, s));
                    }
                }
            }
            t => return Err(format!("reply tag {}", tag::name(t))),
        }
    }
    Err("no final reply after the challenge round".into())
}

/// A client restricted by `network 10.0.0.0/8` connects from 127.0.0.1 and claims
/// `v1:10.9.9.9:0/0`. Correct behaviour: the server refuses the connection, or the daemon
/// evaluates the grant against 127.0.0.1 and denies.
#[tokio::test]
async fn ur014_network_grant_is_checked_against_the_claimed_banner_ip() {
    let _ = tracing_subscriber::fmt()
        .with_test_writer()
        .with_env_filter("msgr=info")
        .try_init();
    let mds_name = AuthName::new(EntityType::MDS, "a");
    let mds_key = CryptoKey::generate_aes(UTime::now());
    let issuer = MonTicketIssuer::new(mds_name.clone(), mds_key.clone(), 1);
    let ctx = AuthContext::new(mds_name, mds_key, auth::ENTITY_MON | auth::ENTITY_OSD);
    ctx.set_rotating(issuer.mds_keystore().rotating);
    let (server, mut events) = Messenger::bind(
        EntityName::new(EntityType::MDS, -1),
        "127.0.0.1:0".parse().unwrap(),
        ctx,
    )
    .await
    .unwrap();
    // The daemon's validator (daemon.rs:189).
    server.set_caps_validator(|v| v.caps.allow_all || v.caps.cap_string().is_some());

    let name = AuthName::new(EntityType::CLIENT, "tenant-b");
    let key = CryptoKey::generate_aes(UTime::now());
    let client = AuthContext::new(name.clone(), key.clone(), auth::ENTITY_MDS);
    *client.client() = issuer.client_for(name, key, 4300).unwrap();

    let claimed = EntityAddr::new(AddrType::LEGACY, "10.9.9.9:0".parse().unwrap(), 0);
    let (conn, tcp_peer, _sock) =
        match connect_claiming(&server, &mut events, &client, claimed).await {
            Ok(x) => x,
            Err(why) => {
                eprintln!("UR-014 daemon probe: claim {claimed} refused ({why})");
                return;
            }
        };

    // The daemon's session funnel.
    let client_id = conn.peer_global_id();
    let mut sessions = SessionMap::default();
    sessions.install_silent(
        client_id,
        Box::new(conn.clone()),
        MClientSession::new(SessionOp::REQUEST_OPEN, 0),
        Vec::new(),
    );
    let session = sessions.get(client_id).expect("session installed");
    // The `network` input of the production request check (server/runtime.rs:1964-1966).
    let checked = addr_of(&session.addr);

    let GrantSet::Grants(grants) =
        GrantSet::parse("allow rw path=/volumes/b network 10.0.0.0/8").unwrap()
    else {
        panic!("grant");
    };
    let allowed =
        |ip| allows(&grants, "a", "volumes/b", 0, 0, 0o777, 1, 1, &[], MAY_READ, 1, 1, ip);
    // Ground truth: the TCP peer is outside 10.0.0.0/8, so the grant denies it.
    assert!(
        !allowed(Some(tcp_peer.ip())),
        "control: the grant denies 127.0.0.1"
    );
    eprintln!(
        "UR-014 daemon probe: TCP peer {tcp_peer}, Session.addr {}, network check input {:?}, \
         grant 'allow rw path=/volumes/b network 10.0.0.0/8' -> {}",
        session.addr,
        checked,
        if allowed(checked) { "ALLOW" } else { "DENY" }
    );
    assert!(
        !allowed(checked),
        "UR-014: client.tenant-b connects from TCP peer {tcp_peer}, outside 10.0.0.0/8, but \
         the daemon checks the `network` grant against Session.addr {}, the banner claim, \
         and allows the request",
        session.addr
    );
}
