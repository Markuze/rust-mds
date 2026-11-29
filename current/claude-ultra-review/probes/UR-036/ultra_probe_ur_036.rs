//! UR-036 probe. A cephx ticket whose MDS cap string is "" or "  " must get
//! no MDS access. C++ refuses the connection: `MDSDaemon::parse_caps` calls
//! `MDSAuthCaps::parse`, which fails for both strings
//! (src/mds/MDSDaemon.cc:1232-1264, src/mds/MDSAuthCaps.cc:141, 427-447).
//!
//! The probe uses a real ticket (MonTicketIssuer), a real msgr1 accept on
//! 127.0.0.1 port 0, the production grant functions (`grant_set`,
//! `Server::note_peer_grants`, `Server::cap_auths_for`) and the production
//! `Server<DaemonJournal>` gates through `daemon::dispatch_client_raw`
//! (OPEN: runtime.rs:1570; request: runtime.rs:1958). The order of the
//! grant calls follows daemon.rs:1664-1666. Only the accept validator is a
//! copy, because daemon.rs:189 installs it inside `run`.

use super::*;
use auth::{AuthContext, AuthName, CryptoKey};
use denc::{EntityName, EntityType};

struct Accepted {
    conn: msgr::Connection,
    server: msgr::Messenger,
    client: msgr::Messenger,
}

/// Mint a ticket with `mds_caps`, connect over 127.0.0.1, and return the
/// server side of the connection, or None if the validator refused it.
async fn accept_with_mds_caps(mds_caps: &str, global_id: u64) -> Option<Accepted> {
    let mds_name = AuthName::new(EntityType::MDS, "a");
    let mds_key = CryptoKey::generate_aes(denc::UTime::now());
    let mut issuer = auth::service::MonTicketIssuer::new(mds_name.clone(), mds_key.clone(), 1);
    issuer.set_caps(auth::ENTITY_MDS, mds_caps);
    let ctx = AuthContext::new(mds_name, mds_key, auth::ENTITY_MON | auth::ENTITY_OSD);
    ctx.set_rotating(issuer.mds_keystore().rotating);
    let (server, mut server_events) = msgr::Messenger::bind(
        EntityName::new(EntityType::MDS, 0),
        "127.0.0.1:0".parse().unwrap(),
        ctx,
    )
    .await
    .unwrap();
    // Verbatim copy of the production validator at daemon.rs:189.
    server.set_caps_validator(|v| v.caps.allow_all || v.caps.cap_string().is_some());

    let name = AuthName::new(EntityType::CLIENT, "tenant");
    let key = CryptoKey::generate_aes(denc::UTime::now());
    let cctx = AuthContext::new(name.clone(), key.clone(), auth::ENTITY_MDS);
    *cctx.client() = issuer.client_for(name, key, global_id).unwrap();
    let (client, _client_events) = msgr::Messenger::bind(
        EntityName::new(EntityType::CLIENT, global_id as i64),
        "127.0.0.1:0".parse().unwrap(),
        cctx,
    )
    .await
    .unwrap();
    let link = client.connect(server.my_addr(), EntityType::MDS);
    link.send(RawMessage::new(22, 1, 1, Bytes::from_static(b"probe")));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        match tokio::time::timeout_at(deadline, server_events.recv()).await {
            Ok(Some(msgr::Event::Accepted { conn })) => {
                return Some(Accepted {
                    conn,
                    server,
                    client,
                });
            }
            Ok(Some(_)) => continue,
            _ => {
                client.shutdown();
                server.shutdown();
                return None;
            }
        }
    }
}

struct Outcome {
    grant_set: crate::auth_caps::GrantSet,
    exported_cap_auths: usize,
    opened: bool,
    session_ops: Vec<(SessionOp, Option<String>, usize)>,
    mkdir_result: Option<i32>,
}

/// Run the production grant path and gates for one accepted connection.
fn drive(accepted: &Accepted, client: u64) -> Outcome {
    let conn = &accepted.conn;
    let grant_set = crate::server::grant_set(conn);
    let mut f = Fixture::new();
    let mut peer = Peer::new(client as u32);
    peer.identity = crate::session::ClientLink::authenticated_identity(conn).unwrap();
    // As daemon.rs:1664-1666: note the grants, export them, dispatch.
    f.server.note_peer_grants(client, conn);
    let cap_auths = f.server.cap_auths_for(conn);
    let exported_cap_auths = cap_auths.len();
    let mut open = MClientSession::new(SessionOp::REQUEST_OPEN, 0);
    open.metadata.insert("root".into(), "/".into());
    crate::daemon::dispatch_client_raw(
        &mut f.server,
        &mut f.sessions,
        client,
        Box::new(peer.clone()),
        cap_auths.clone(),
        open.to_raw(peer.features()),
    );
    f.drain();
    let opened = f.sessions.get(client).is_some_and(|s| s.is_open());
    let session_ops = peer
        .output
        .lock()
        .unwrap()
        .iter()
        .filter(|raw| raw.msg_type == proto::msg_type::CLIENT_SESSION)
        .map(|raw| MClientSession::from_raw(raw.clone()).unwrap())
        .map(|m| (m.op, m.error_string().map(str::to_owned), m.cap_auths.len()))
        .collect();
    let mut mkdir_result = None;
    if opened {
        let mut mkdir = proto::MClientRequest::new(1, MdsOp::MKDIR);
        mkdir.path = WireFilePath::new(1, "other-tenant".to_owned());
        mkdir.head.flags = proto::request::request_flags::WANT_DENTRY;
        crate::daemon::dispatch_client_raw(
            &mut f.server,
            &mut f.sessions,
            client,
            Box::new(peer.clone()),
            cap_auths,
            mkdir.to_raw(peer.features()),
        );
        f.drain();
        mkdir_result = peer
            .output
            .lock()
            .unwrap()
            .iter()
            .filter(|raw| raw.msg_type == proto::msg_type::CLIENT_REPLY)
            .map(|raw| MClientReply::from_raw(raw.clone()).unwrap())
            .find(|reply| reply.tid == 1)
            .map(|reply| reply.result);
    }
    Outcome {
        grant_set,
        exported_cap_auths,
        opened,
        session_ops,
        mkdir_result,
    }
}

/// Calibration. These pass at HEAD: a path grant and a non-empty invalid
/// string both refuse an OPEN of the root "/" at the production gate.
#[tokio::test]
async fn ur036_control_path_grant_and_invalid_string_refuse_root_open() {
    for (i, caps) in ["allow rw path=/volumes/a", "allow x"].into_iter().enumerate() {
        let client = 4200 + i as u64;
        let accepted = accept_with_mds_caps(caps, client)
            .await
            .expect("control ticket must pass accept");
        let out = drive(&accepted, client);
        println!(
            "UR-036 control caps={caps:?}: grant_set={:?} opened={} session_ops={:?}",
            out.grant_set, out.opened, out.session_ops
        );
        assert!(!matches!(
            out.grant_set,
            crate::auth_caps::GrantSet::Unrestricted
        ));
        assert!(!out.opened);
        assert!(
            out.session_ops
                .iter()
                .any(|(op, why, _)| *op == SessionOp::REJECT
                    && why.as_deref() == Some("mds cap rejected"))
        );
        accepted.client.shutdown();
        accepted.server.shutdown();
    }
}

#[tokio::test]
async fn ur036_empty_or_blank_mds_cap_ticket_gets_no_access() {
    let mut violations = Vec::new();
    for (i, caps) in ["", "  "].into_iter().enumerate() {
        let client = 4100 + i as u64;
        let Some(accepted) = accept_with_mds_caps(caps, client).await else {
            println!("UR-036 caps={caps:?}: refused at accept (C++ behaviour)");
            continue;
        };
        let info = accepted.conn.peer_caps().unwrap();
        println!(
            "UR-036 caps={caps:?}: accepted; ticket mds caps blob {} bytes, allow_all={}, cap_string={:?}",
            info.caps.len(),
            info.allow_all,
            info.cap_string()
        );
        violations.push(format!(
            "caps={caps:?}: accepted by the daemon.rs:189 validator (C++ ms_handle_fast_authentication refuses it)"
        ));
        let out = drive(&accepted, client);
        println!(
            "UR-036 caps={caps:?}: grant_set={:?} cap_auths_for={} entries opened={} session_ops={:?} mkdir(/other-tenant)={:?}",
            out.grant_set, out.exported_cap_auths, out.opened, out.session_ops, out.mkdir_result
        );
        if matches!(out.grant_set, crate::auth_caps::GrantSet::Unrestricted) {
            violations.push(format!("caps={caps:?}: grant_set() = Unrestricted"));
        }
        if out.opened {
            violations.push(format!(
                "caps={caps:?}: REQUEST_OPEN of root \"/\" opened a session; OPEN exported {} cap_auths (no restriction for the client)",
                out.exported_cap_auths
            ));
        }
        if out.mkdir_result == Some(0) {
            violations.push(format!(
                "caps={caps:?}: MKDIR /other-tenant at the namespace root succeeded (result 0, not -13)"
            ));
        }
        accepted.client.shutdown();
        accepted.server.shutdown();
    }
    assert!(
        violations.is_empty(),
        "UR-036: an empty or blank MDS cap string grants unrestricted access:\n{}",
        violations.join("\n")
    );
}
