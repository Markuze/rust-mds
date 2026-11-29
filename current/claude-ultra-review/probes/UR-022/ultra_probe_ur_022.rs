//! Probe UR-022 (daemon half). One invalid element of a final reconnect
//! chunk stops the whole rank. Every successor loads the same durable state,
//! the client sends the same reconnect, and the successor stops again.
//!
//! Each test asserts the C++ behaviour. `Server::handle_client_reconnect`
//! (src/mds/Server.cc:1705-1722) records an unknown realm, sends a cap on an
//! unknown inode to `rejoin_recovered_caps` (Server.cc:1753), and
//! `Server::recover_filelocks` (Server.cc:1945-1965) inserts locks without a
//! type or range check. The rank stays up and installs the valid cap.

use super::*;

/// The durable input of a successor: the predecessor's checkpoint and its
/// session rows. A rank that fail-stops in reconnect appends no record.
struct Durable {
    state: engine::EngineCheckpoint,
    rows: Vec<SessionRecord>,
    owner: OwnerToken,
    next_incarnation: u64,
}

fn durable(f: &Fixture) -> Durable {
    Durable {
        state: f.server.engine.checkpoint().unwrap(),
        rows: f.server.runtime.as_ref().unwrap().rows.values().cloned().collect(),
        owner: f.server.owner(),
        next_incarnation: f.next_incarnation,
    }
}

/// `Fixture::cold_restore` from saved durable state. A failed engine refuses
/// `checkpoint()`, so the successor cannot read it from the failed server.
fn successor(f: &mut Fixture, d: &Durable) {
    let config = EngineConfig::default();
    let rank = store::RankOwner {
        rank: 0,
        incarnation: d.owner.incarnation,
        gid: d.owner.gid,
    };
    let loaded = Loaded {
        identity: store::StoreIdentity {
            cluster_fsid: [7; 16],
            filesystem_id: 3,
            metadata_pool: 6,
        },
        owner: d.owner,
        tail: d.state.covered_seq,
        checkpoint: store::CheckpointDescriptor {
            generation: 1,
            covered_seq: d.state.covered_seq,
            manifest_name: "ur-022".into(),
            manifest_checksum: 0,
        },
        state: d.state.clone(),
        records: vec![],
        sessions: store::RankSessionState {
            control: store::SessionsInspection {
                required_semantics: engine::RecoverySemantics::RetainedTargets3,
                owner: rank,
                writer: store::WriterIdentity {
                    rank_owner: rank,
                    addresses: EntityAddrVec(vec![Peer::new(1).addr]),
                },
                predecessor: None,
                revision: 1,
                next_incarnation: d.next_incarnation,
            },
            records: d.rows.clone(),
        },
        initial_range: config.ino_lease,
        barrier: 9,
    };
    f.initial_trim = loaded.tail;
    let (tx, commands) = mpsc::channel(4096);
    f.server = Server::from_loaded(
        "a".into(),
        2,
        1,
        loaded,
        config,
        &store::Limits::default(),
        tx,
        1,
        16,
        Duration::from_secs(30),
    )
    .unwrap();
    f.sessions = SessionMap::default();
    f.commands = commands;
    f.drain();
    assert!(!f.server.try_finish_recovery(&mut f.sessions));
    f.server
        .confirm_reconnect(Instant::now(), Duration::from_secs(45));
}

#[derive(Debug)]
#[allow(dead_code)]
struct Outcome {
    fatal: Option<String>,
    engine_failure: Option<engine::JournalError>,
    valid_cap_installed: bool,
    fcntl_locks: usize,
    gather_len: usize,
    writes_after_attach: Vec<&'static str>,
}

/// One successor generation. The client reconnects on a new connection, the
/// silent durable attachment completes, and the runtime applies the chunk.
fn generation(
    f: &mut Fixture,
    d: &mut Durable,
    nonce: u32,
    ino: u64,
    msg: &proto::MClientReconnect,
) -> Outcome {
    successor(f, d);
    let peer = Peer::new(nonce);
    f.send(42, &peer, msg.clone());
    let attach = f.commands.try_recv().expect("silent durable attachment");
    let CommandKind::Open(identity) = attach.kind else {
        panic!("expected attachment");
    };
    let key = f.durable_keys[&42];
    f.server.on_storage_event(
        &mut f.sessions,
        attach.owner,
        attach.operation,
        EventKind::Opened(SessionRecord {
            key,
            identity,
            lifecycle: SessionLifecycle::Open,
            cleanup_seq: None,
        }),
    );
    for _ in 0..8 {
        f.server.pump(&mut f.sessions, 32);
    }
    let mut writes_after_attach = Vec::new();
    while let Ok(command) = f.commands.try_recv() {
        writes_after_attach.push(match command.kind {
            CommandKind::Append { .. } => "Append",
            CommandKind::TrimInitial => "TrimInitial",
            CommandKind::Open(_) => "Open",
            CommandKind::Closing(_) => "Closing",
            CommandKind::Closed { .. } => "Closed",
            CommandKind::Checkpoint(_) => "Checkpoint",
        });
    }
    // The store keeps the attachment row. The next successor loads it.
    d.rows = f
        .server
        .runtime
        .as_ref()
        .unwrap()
        .rows
        .values()
        .cloned()
        .collect();
    Outcome {
        fatal: f.server.fatal_error().map(str::to_owned),
        engine_failure: f.server.engine.failure(),
        valid_cap_installed: f.server.engine.cap(ino, 42).is_some(),
        fcntl_locks: f.server.engine.file_locks(ino, false).len(),
        gather_len: f.server.gather_len(),
        writes_after_attach,
    }
}

/// Client 42 holds a cap on a new regular file.
fn file_with_cap() -> (Fixture, Peer, u64, u64) {
    let mut f = Fixture::new();
    let old = Peer::new(10);
    f.open(42, &old);
    let ino = f.create(42, &old);
    let cap_id = f.server.engine.cap(ino, 42).unwrap().cap_id;
    (f, old, ino, cap_id)
}

/// A final v5 chunk with the valid cap and the root realm.
fn final_chunk(ino: u64, cap_id: u64) -> proto::MClientReconnect {
    proto::MClientReconnect {
        caps: [(
            ino,
            proto::CapReconnect {
                cap_id,
                wanted: 0x181,
                issued: 0x181,
                snaprealm: 1,
                ..Default::default()
            },
        )]
        .into(),
        realms: vec![proto::SnaprealmReconnect {
            ino: 1,
            seq: 1,
            parent: 0,
        }],
        more: false,
        version: 5,
    }
}

/// Three successors load the same durable state and receive the same
/// reconnect. Each one must stay up and install the valid cap.
fn three_successors(
    label: &str,
    f: &mut Fixture,
    d: &mut Durable,
    ino: u64,
    msg: &proto::MClientReconnect,
    fcntl_locks: usize,
) {
    let outcomes: Vec<Outcome> = (0..3u32)
        .map(|n| generation(f, d, 20 + n, ino, msg))
        .collect();
    for (n, o) in outcomes.iter().enumerate() {
        eprintln!("UR-022 {label}: successor {}: {o:?}", n + 1);
    }
    for (n, o) in outcomes.iter().enumerate() {
        assert!(
            o.fatal.is_none()
                && o.valid_cap_installed
                && o.fcntl_locks == fcntl_locks
                && o.gather_len == 0,
            "UR-022 {label}: successor {} of 3: one invalid reconnect element must not \
             stop the rank; outcome {o:?}",
            n + 1
        );
    }
}

#[test]
fn ur022_cap_on_unknown_inode_stops_every_successor() {
    let (mut f, _old, ino, cap_id) = file_with_cap();
    let mut d = durable(&f);
    let mut msg = final_chunk(ino, cap_id);
    // One extra cap on an inode the rank does not have (a stale or crafted
    // client). C++ hands it to rejoin_recovered_caps and keeps the rank up.
    msg.caps.insert(
        ino + 100,
        proto::CapReconnect {
            cap_id: cap_id + 1,
            wanted: 0x181,
            issued: 0x181,
            snaprealm: 1,
            ..Default::default()
        },
    );
    three_successors("unknown-inode cap", &mut f, &mut d, ino, &msg, 0);
}

#[test]
fn ur022_unknown_realm_stops_every_successor() {
    let (mut f, _old, ino, cap_id) = file_with_cap();
    let mut d = durable(&f);
    let mut msg = final_chunk(ino, cap_id);
    // A realm whose root inode the rank does not have, for example a quota or
    // subvolume root purged while this client still lists it. C++ records it
    // with add_reconnected_snaprealm (Server.cc:1705-1722).
    msg.realms.push(proto::SnaprealmReconnect {
        ino: ino + 200,
        seq: 1,
        parent: 1,
    });
    three_successors("unknown realm", &mut f, &mut d, ino, &msg, 0);
}

#[test]
fn ur022_lock_granted_by_setfilelock_stops_every_successor() {
    let (mut f, old, ino, cap_id) = file_with_cap();
    // libcephfs ceph_ll_setlk with l_start 200 and l_len -100 (POSIX: bytes
    // 100..199). Client::_do_filelock (src/client/Client.cc:13783-13784)
    // copies l_len unchanged, so the wire length is 2^64 - 100.
    let length = (-100i64) as u64;
    let owner = (1u64 << 63) | 77;
    let mut lock = proto::MClientRequest::new(2, MdsOp::SETFILELOCK);
    lock.path = WireFilePath::new(ino, "");
    lock.head.args = proto::request::FilelockArgs {
        rule: proto::types::filelock::RULE_FCNTL,
        lock_type: proto::types::filelock::EXCL,
        owner,
        pid: 0,
        start: 200,
        length,
        wait: 0,
    }
    .to_args();
    f.send(42, &old, lock);
    f.drain();
    let reply = old
        .output
        .lock()
        .unwrap()
        .iter()
        .filter(|raw| raw.msg_type == proto::msg_type::CLIENT_REPLY)
        .map(|raw| MClientReply::from_raw(raw.clone()).unwrap())
        .find(|reply| reply.tid == 2)
        .expect("SETFILELOCK reply");
    let held = f.server.engine.file_locks(ino, false);
    eprintln!(
        "UR-022 granted lock: SETFILELOCK result {} held {held:?}",
        reply.result
    );
    assert_eq!(reply.result, 0, "precondition: SETFILELOCK grants the range");
    assert_eq!(held.len(), 1, "precondition: the rank holds the lock");
    let mut d = durable(&f);
    let mut msg = final_chunk(ino, cap_id);
    // At reconnect the client resends the lock that the rank granted.
    msg.caps.get_mut(&ino).unwrap().flockbl = proto::FlockState {
        fcntl: vec![proto::FileLock {
            start: 200,
            length,
            client: 42,
            owner,
            pid: 0,
            lock_type: proto::types::filelock::EXCL,
        }],
        flock: vec![],
    }
    .encode();
    three_successors("granted lock", &mut f, &mut d, ino, &msg, 1);
}

/// Control: the same harness with only valid elements and a bounded lock.
/// It passes at HEAD, so the failures above come from the one invalid element.
#[test]
fn ur022_control_valid_chunk_completes_in_every_successor() {
    let (mut f, old, ino, cap_id) = file_with_cap();
    let owner = (1u64 << 63) | 77;
    let mut lock = proto::MClientRequest::new(2, MdsOp::SETFILELOCK);
    lock.path = WireFilePath::new(ino, "");
    lock.head.args = proto::request::FilelockArgs {
        rule: proto::types::filelock::RULE_FCNTL,
        lock_type: proto::types::filelock::EXCL,
        owner,
        pid: 0,
        start: 200,
        length: 100,
        wait: 0,
    }
    .to_args();
    f.send(42, &old, lock);
    f.drain();
    assert_eq!(f.server.engine.file_locks(ino, false).len(), 1);
    let mut d = durable(&f);
    let mut msg = final_chunk(ino, cap_id);
    msg.caps.get_mut(&ino).unwrap().flockbl = proto::FlockState {
        fcntl: vec![proto::FileLock {
            start: 200,
            length: 100,
            client: 42,
            owner,
            pid: 0,
            lock_type: proto::types::filelock::EXCL,
        }],
        flock: vec![],
    }
    .encode();
    three_successors("control", &mut f, &mut d, ino, &msg, 1);
}
