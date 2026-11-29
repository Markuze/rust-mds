//! UR-009 probe. A full WAL with a non-quiescent engine must still give a
//! permit to the work that restores quiescence. Each `ur009_*` test asserts
//! the correct behaviour, so it fails while the defect exists. The
//! `ur009_control_*` test runs the same scenarios with room in the WAL; it
//! must pass, which shows that the scenarios and assertions are sound.
//!
//! The small budget is `rmds_max_wal_bytes = 8 MiB` with the default 1 MiB
//! record bound. config.rs accepts this smallest ratio (8), so
//! `DaemonJournal::max_keys` is 8 and the checkpoint threshold is 4 records.
//! The P0 default (64 keys, threshold 16) only moves the limit; one test
//! uses it.

use super::*;

fn small_wal() -> store::Limits {
    store::Limits {
        max_wal_bytes: 8 << 20,
        ..Default::default()
    }
}

/// `Fixture::new` with explicit store limits (the shared fixture hard-codes
/// `store::Limits::default()`).
fn fixture(limits: store::Limits) -> Fixture {
    let config = EngineConfig::default();
    let state = Engine::new(config.clone(), crate::journal::SeedJournal::new())
        .checkpoint()
        .unwrap();
    let owner = OwnerToken {
        shard_epoch: 1,
        rank: 0,
        incarnation: 1,
        gid: 1,
    };
    let rank_owner = store::RankOwner {
        rank: 0,
        incarnation: 1,
        gid: 1,
    };
    let loaded = Loaded {
        identity: store::StoreIdentity {
            cluster_fsid: [7; 16],
            filesystem_id: 3,
            metadata_pool: 6,
        },
        owner,
        tail: state.covered_seq,
        checkpoint: store::CheckpointDescriptor {
            generation: 1,
            covered_seq: state.covered_seq,
            manifest_name: "fixture".into(),
            manifest_checksum: 0,
        },
        state,
        records: vec![],
        sessions: store::RankSessionState {
            control: store::SessionsInspection {
                required_semantics: engine::RecoverySemantics::RetainedTargets3,
                owner: rank_owner,
                writer: store::WriterIdentity {
                    rank_owner,
                    addresses: EntityAddrVec(vec![Peer::new(1).addr]),
                },
                predecessor: None,
                revision: 1,
                next_incarnation: 1,
            },
            records: vec![],
        },
        initial_range: config.ino_lease,
        barrier: 0,
    };
    let (tx, commands) = mpsc::channel(4096);
    let server = Server::from_loaded(
        "a".into(),
        1,
        1,
        loaded,
        config,
        &limits,
        tx,
        1,
        16,
        Duration::from_secs(30),
    )
    .unwrap();
    let mut f = Fixture {
        server,
        sessions: SessionMap::default(),
        commands,
        next_incarnation: 1,
        durable_keys: HashMap::new(),
        events: vec![],
        initial_trim: 1,
    };
    f.drain();
    assert!(!f.server.try_finish_recovery(&mut f.sessions));
    assert!(f.server.recovery_structural_done());
    f.drain();
    assert!(f.server.try_finish_recovery(&mut f.sessions));
    f.server.pause_data_work(false);
    f
}

/// An unmodified client sends its oldest unfinished tid. All earlier
/// requests have finished here, so the retry table can drop them.
fn request(tid: u64, op: MdsOp, path: WireFilePath) -> proto::MClientRequest {
    let mut r = proto::MClientRequest::new(tid, op);
    r.path = path;
    r.head.oldest_client_tid = tid;
    r
}

fn reply(peer: &Peer, tid: u64) -> Option<MClientReply> {
    peer.output
        .lock()
        .unwrap()
        .iter()
        .filter(|raw| raw.msg_type == proto::msg_type::CLIENT_REPLY)
        .map(|raw| MClientReply::from_raw(raw.clone()).unwrap())
        .find(|reply| reply.tid == tid)
}

fn create(f: &mut Fixture, client: u64, peer: &Peer, tid: u64, name: &str) -> u64 {
    let mut r = request(tid, MdsOp::CREATE, WireFilePath::new(1, name.to_string()));
    r.head.flags = proto::request::request_flags::WANT_DENTRY;
    r.head.args = proto::request::OpenArgs {
        flags: proto::open_flags::CREAT | proto::open_flags::RDWR,
        mode: 0o644,
        pool: 2,
        ..Default::default()
    }
    .to_args();
    f.send(client, peer, r);
    f.drain();
    let reply = reply(peer, tid).expect("CREATE reply");
    assert_eq!(reply.result, 0);
    reply.trace.target.unwrap().ino
}

fn try_open(f: &mut Fixture, client: u64, peer: &Peer) -> bool {
    f.send(
        client,
        peer,
        MClientSession::new(SessionOp::REQUEST_OPEN, 0),
    );
    f.drain();
    f.sessions.get(client).is_some_and(|s| s.is_open())
}

/// Acknowledge every REVOKE as the kernel does: UPDATE with the new caps.
fn ack_revokes(f: &mut Fixture, client: u64, peer: &Peer, seen: &mut usize) -> usize {
    let mut acks = 0;
    for _ in 0..8 {
        let batch: Vec<RawMessage> = {
            let out = peer.output.lock().unwrap();
            let batch = out[*seen..].to_vec();
            *seen = out.len();
            batch
        };
        let mut acked = false;
        for raw in batch {
            if raw.msg_type != proto::msg_type::CLIENT_CAPS {
                continue;
            }
            let m = MClientCaps::from_raw(raw).unwrap();
            if m.op != CapOp::REVOKE {
                continue;
            }
            f.send(
                client,
                peer,
                MClientCaps {
                    op: CapOp::UPDATE,
                    ino: m.ino,
                    cap_id: m.cap_id,
                    seq: m.seq,
                    issue_seq: m.issue_seq,
                    caps: m.caps,
                    wanted: m.wanted,
                    migrate_seq: m.migrate_seq,
                    ..Default::default()
                },
            );
            acked = true;
            acks += 1;
        }
        f.drain();
        if !acked {
            break;
        }
    }
    acks
}

fn commits(f: &Fixture) -> usize {
    f.events.iter().filter(|e| **e == "Commit").count()
}

fn pressure(f: &Fixture) -> bool {
    f.server.runtime.as_ref().unwrap().pressure
}

fn wal(f: &Fixture) -> String {
    let r = f.server.runtime.as_ref().unwrap();
    let j = f.server.engine.journal();
    format!(
        "retained={} max_keys={} durable_seq={} checkpoint_seq={} pressure={} checkpoint_wanted={} \
         checkpoint_busy={} replay_quiescent={} has_work={} state={:?} control_queue={} normal_queue={} fatal={:?}",
        j.retained(),
        j.max_keys(),
        f.server.engine.durable_seq(),
        r.checkpoint_seq,
        r.pressure,
        r.checkpoint_wanted,
        r.checkpoint_busy,
        f.server.engine.replay_quiescent(),
        f.server.has_work(),
        r.state,
        r.control.len(),
        r.normal.len(),
        f.server.fatal_error(),
    )
}

fn assert_clean_wal(f: &Fixture, what: &str) {
    assert!(
        !pressure(f) && f.server.engine.journal().retained() < f.server.engine.journal().max_keys(),
        "precondition before {what}: the setup itself must not fill the WAL: {}",
        wal(f)
    );
}

/// Ticks keep arriving on a live rank. They must not be needed, but they
/// show that no later event clears the state.
fn later_ticks(f: &mut Fixture) {
    for _ in 0..3 {
        f.server.tick(&mut f.sessions);
        f.drain();
    }
}

/// The data worker: finish every size probe that eviction queued. Each
/// completion is a control input (EngineInput::LifecycleCompleted).
fn complete_size_jobs(f: &mut Fixture) -> usize {
    let jobs: Vec<_> = f
        .server
        .ready_jobs()
        .into_iter()
        .filter(|job| matches!(job.kind, engine::LifecycleKind::RecoverSize { .. }))
        .collect();
    for job in &jobs {
        f.server.lifecycle_completed(
            job.id,
            engine::LifecycleResult::Recovered {
                size: 0,
                mtime: engine::Timestamp::new(42, 0),
            },
        );
    }
    f.drain();
    jobs.len()
}

/// A second client opens a session and sends MKDIR. The session OPEN is a
/// rank-row store command, not a WAL record.
fn other_client_mkdir(f: &mut Fixture) -> (bool, bool) {
    let other = Peer::new(20);
    let open = try_open(f, 43, &other);
    f.send(
        43,
        &other,
        request(1, MdsOp::MKDIR, WireFilePath::new(1, "other-client")),
    );
    f.drain();
    (open, reply(&other, 1).is_some())
}

/// X03-01 primary trigger. A process exits with `files` unlinked open files.
/// The kernel batches their caps into one CAP_RELEASE (up to
/// CEPH_CAPS_PER_RELEASE, about 170 items per 4 KiB page). Every last-cap
/// release of a stray submits one Purge record in its own continuation step.
fn cap_release_of_strays(limits: store::Limits, files: u64) -> (bool, String) {
    let mut f = fixture(limits);
    let peer = Peer::new(10);
    f.open(42, &peer);
    let mut tid = 0;
    let mut inos = Vec::new();
    for n in 0..files {
        tid += 1;
        inos.push(create(&mut f, 42, &peer, tid, &format!("tmp{n}")));
    }
    let mut seen = peer.output.lock().unwrap().len();
    for n in 0..files {
        tid += 1;
        f.send(
            42,
            &peer,
            request(tid, MdsOp::UNLINK, WireFilePath::new(1, format!("tmp{n}"))),
        );
        f.drain();
        ack_revokes(&mut f, 42, &peer, &mut seen);
        assert_eq!(reply(&peer, tid).expect("UNLINK reply").result, 0);
    }
    // A later finished request moves oldest_client_tid past every UNLINK.
    tid += 1;
    f.send(
        42,
        &peer,
        request(tid, MdsOp::MKDIR, WireFilePath::new(1, "sync")),
    );
    f.drain();
    assert_eq!(reply(&peer, tid).expect("MKDIR reply").result, 0);
    for ino in &inos {
        assert_eq!(f.server.engine.inode(*ino).unwrap().nlink, 0);
        assert!(f.server.engine.cap(*ino, 42).is_some());
    }
    assert_clean_wal(&f, "CAP_RELEASE");
    let before = wal(&f);
    let commits_before = commits(&f);

    let caps = inos
        .iter()
        .map(|ino| {
            let cap = f.server.engine.cap(*ino, 42).unwrap();
            CapItem {
                ino: *ino,
                cap_id: cap.cap_id,
                migrate_seq: cap.mseq,
                issue_seq: cap.last_issue,
            }
        })
        .collect();
    f.send(
        42,
        &peer,
        proto::MClientCapRelease {
            caps,
            osd_epoch_barrier: 0,
        },
    );
    f.drain();
    later_ticks(&mut f);
    let after = wal(&f);
    let release_commits = commits(&f) - commits_before;
    let strays_left = inos
        .iter()
        .filter(|ino| f.server.engine.inode(**ino).is_some())
        .count();
    let caps_left = inos
        .iter()
        .filter(|ino| f.server.engine.cap(**ino, 42).is_some())
        .count();
    tid += 1;
    f.send(
        42,
        &peer,
        request(tid, MdsOp::MKDIR, WireFilePath::new(1, "after-release")),
    );
    f.drain();
    let same_reply = reply(&peer, tid).is_some();
    let (other_open, other_reply) = other_client_mkdir(&mut f);
    let ok = strays_left == 0 && caps_left == 0 && same_reply && other_reply && !pressure(&f);
    let report = format!(
        "\n  [CAP_RELEASE of {files} strays] before: {before}\
         \n  [CAP_RELEASE of {files} strays] after release + 3 ticks: {after}\
         \n  [CAP_RELEASE of {files} strays] records committed by the release continuation: {release_commits}\
         \n  [CAP_RELEASE of {files} strays] strays left: {strays_left}/{files}; client caps left: {caps_left}/{files}\
         \n  [CAP_RELEASE of {files} strays] later MKDIR reply, same client: {same_reply}; second client open: {other_open}, MKDIR reply: {other_reply}\
         \n  [CAP_RELEASE of {files} strays] final: {}",
        wal(&f)
    );
    eprintln!("UR-009 probe:{report}");
    (ok, report)
}

/// X03-01 second trigger and the probe hint. One session holds writable
/// ranges on `files` files. REQUEST_CLOSE (kill = false) and eviction
/// (kill = true) run close_step, which writes one ClientRanges record per cap.
fn close_with_ranges(limits: store::Limits, files: u64, evict: bool) -> (bool, String) {
    let mut f = fixture(limits);
    let peer = Peer::new(10);
    f.open(42, &peer);
    let inos: Vec<u64> = (1..=files)
        .map(|tid| create(&mut f, 42, &peer, tid, &format!("w{tid}")))
        .collect();
    for ino in &inos {
        assert!(
            f.server
                .engine
                .inode(*ino)
                .unwrap()
                .client_ranges
                .contains_key(&42)
        );
    }
    assert_clean_wal(&f, "close");
    let before = wal(&f);
    let commits_before = commits(&f);
    let how = if evict {
        let (tx, mut evictions) = mpsc::channel(4);
        f.server.set_evict_channel(tx);
        f.server.request_eviction(&mut f.sessions, 42);
        assert!(
            f.server
                .finish_eviction(&mut f.sessions, evictions.try_recv().unwrap(), 9)
        );
        "eviction kill=true"
    } else {
        let seq = f.sessions.get(42).unwrap().push_seq();
        f.send(
            42,
            &peer,
            MClientSession::new(SessionOp::REQUEST_CLOSE, seq),
        );
        "REQUEST_CLOSE kill=false"
    };
    f.drain();
    later_ticks(&mut f);
    let size_jobs = complete_size_jobs(&mut f);
    let after = wal(&f);
    let close_commits = commits(&f) - commits_before;
    let caps_left = inos
        .iter()
        .filter(|ino| f.server.engine.cap(**ino, 42).is_some())
        .count();
    let r = f.server.runtime.as_ref().unwrap();
    let row = r
        .rows
        .values()
        .filter(|row| row.key.client == 42)
        .map(|row| row.lifecycle)
        .last();
    let closed = f.sessions.get(42).is_none()
        && !r.keys.contains_key(&42)
        && row == Some(SessionLifecycle::Closed);
    let store_events: Vec<_> = f.events.iter().rev().take(3).rev().copied().collect();
    let (other_open, other_reply) = other_client_mkdir(&mut f);
    let ok = closed && caps_left == 0 && other_reply && !pressure(&f);
    let report = format!(
        "\n  [{how}, {files} files] before: {before}\
         \n  [{how}, {files} files] after close + 3 ticks + {size_jobs} size-job completions: {after}\
         \n  [{how}, {files} files] records committed by the close continuation: {close_commits}\
         \n  [{how}, {files} files] session closed: {closed}; rank row: {row:?}; caps left: {caps_left}/{files}; last store events: {store_events:?}\
         \n  [{how}, {files} files] second client open: {other_open}, MKDIR reply: {other_reply}\
         \n  [{how}, {files} files] final: {}",
        wal(&f)
    );
    eprintln!("UR-009 probe:{report}");
    (ok, report)
}

/// U14-02 / U19-01 (design/scale-bottleneck-review.md B06). A GETATTR parks
/// on a revoke. Dirty flushes of another client fill the WAL. The revoke
/// acknowledgement that unparks the request must still be stepped.
fn parked_revoke(limits: store::Limits, flushes: u64) -> (bool, String) {
    let mut f = fixture(limits);
    let writer = Peer::new(10);
    let flusher = Peer::new(30);
    let reader = Peer::new(20);
    f.open(42, &writer);
    let x = create(&mut f, 42, &writer, 1, "shared");
    f.open(44, &flusher);
    let y = create(&mut f, 44, &flusher, 1, "own");
    assert!(try_open(&mut f, 43, &reader));
    assert_clean_wal(&f, "parked GETATTR");
    let issued = f.server.engine.cap(x, 42).unwrap().issued();
    let mut seen = writer.output.lock().unwrap().len();

    let mut getattr = request(1, MdsOp::GETATTR, WireFilePath::new(x, ""));
    getattr.head.args = proto::RequestArgs::with_getattr_mask(engine::consts::CEPH_CAP_FILE_SHARED);
    f.send(43, &reader, getattr);
    f.drain();
    let revokes = writer.output.lock().unwrap()[seen..]
        .iter()
        .filter(|raw| raw.msg_type == proto::msg_type::CLIENT_CAPS)
        .map(|raw| MClientCaps::from_raw(raw.clone()).unwrap())
        .filter(|m| m.op == CapOp::REVOKE)
        .count();
    assert!(
        revokes > 0 && reply(&reader, 1).is_none(),
        "precondition: GETATTR must park on a revoke of the writer's caps (issued {issued:#x})"
    );
    let parked = wal(&f);

    // The flushing client fsyncs its own file, one CapUpdate record each.
    let commits_before = commits(&f);
    for k in 0..flushes {
        let cap = f.server.engine.cap(y, 44).unwrap();
        let flush = MClientCaps {
            op: CapOp::FLUSH,
            ino: y,
            cap_id: cap.cap_id,
            seq: cap.last_sent,
            issue_seq: cap.last_issue,
            caps: cap.issued(),
            wanted: cap.wanted(),
            dirty: proto::types::cap::FILE_WR,
            tid: 100 + k,
            oldest_flush_tid: 100 + k,
            size: 4096 * (k + 1),
            ..Default::default()
        };
        f.send(44, &flusher, flush);
        f.drain();
    }
    let flush_commits = commits(&f) - commits_before;
    let after_flushes = wal(&f);

    // The writer finishes writeback and acknowledges the revoke.
    let acks = ack_revokes(&mut f, 42, &writer, &mut seen);
    later_ticks(&mut f);
    let getattr_reply = reply(&reader, 1).is_some();
    let ok = getattr_reply && !pressure(&f);
    let report = format!(
        "\n  [parked GETATTR + {flushes} dirty FLUSH] parked: {parked}\
         \n  [parked GETATTR + {flushes} dirty FLUSH] after flushes ({flush_commits} committed): {after_flushes}\
         \n  [parked GETATTR + {flushes} dirty FLUSH] revoke acks sent: {acks}; after ack + 3 ticks: {}\
         \n  [parked GETATTR + {flushes} dirty FLUSH] GETATTR reply: {getattr_reply}",
        wal(&f)
    );
    eprintln!("UR-009 probe:{report}");
    (ok, report)
}

#[test]
fn ur009_cap_release_batch_of_strays_finishes_at_full_wal() {
    let (ok, report) = cap_release_of_strays(small_wal(), 12);
    assert!(
        ok,
        "UR-009: one CAP_RELEASE of 12 strays at an 8-key WAL must purge every stray, checkpoint and keep serving; \
         instead the continuation stopped without a permit and the rank wedged:{report}"
    );
}

#[test]
fn ur009_cap_release_batch_of_strays_finishes_at_default_wal() {
    let (ok, report) = cap_release_of_strays(store::Limits::default(), 70);
    assert!(
        ok,
        "UR-009: one CAP_RELEASE of 70 strays at the default 64-key WAL must purge every stray, checkpoint and keep serving; \
         instead the continuation stopped without a permit and the rank wedged:{report}"
    );
}

#[test]
fn ur009_close_of_session_with_writable_ranges_finishes_at_full_wal() {
    let mut problems = String::new();
    for evict in [false, true] {
        let (ok, report) = close_with_ranges(small_wal(), 12, evict);
        if !ok {
            problems.push_str(&report);
        }
    }
    assert!(
        problems.is_empty(),
        "UR-009: a session close with 12 writable ranges at an 8-key WAL must finish and the rank must keep serving; \
         instead the close continuation stopped without a permit:{problems}"
    );
}

#[test]
fn ur009_revoke_ack_runs_after_dirty_flushes_fill_wal_during_parked_wait() {
    let (ok, report) = parked_revoke(small_wal(), 10);
    assert!(
        ok,
        "UR-009: the revoke acknowledgement must unpark GETATTR after the WAL fills; \
         instead the ack never got a permit and the rank wedged:{report}"
    );
}

/// Control: the same scenarios with fewer records than free WAL keys. This
/// must pass at HEAD; it shows that only the full WAL causes the failures.
#[test]
fn ur009_control_same_scenarios_pass_when_wal_has_room() {
    let mut problems = String::new();
    for (ok, report) in [
        cap_release_of_strays(store::Limits::default(), 12),
        close_with_ranges(store::Limits::default(), 12, false),
        close_with_ranges(store::Limits::default(), 12, true),
        parked_revoke(store::Limits::default(), 10),
    ] {
        if !ok {
            problems.push_str(&report);
        }
    }
    assert!(
        problems.is_empty(),
        "control scenarios failed with a 64-key WAL:{problems}"
    );
}
