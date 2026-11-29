//! Probe UR-021: the caps of a client that has a parked SETFILELOCK wait on a
//! file do not block holds on that file.
//!
//! `Engine::hold_satisfied` skips every cap of such a client
//! (`caps_do_not_block_hold` -> `lock_wait_on`, crates/engine/src/engine/
//! mod.rs:1305-1351). `acquire_holds` still sends the REVOKE, but the request
//! of the other client runs at once. C++ `Locker` has no such exemption: the
//! filelock/authlock xlock or rdlock waits for the cap gather.
//!
//! Every scenario runs through the production `Engine::step` path, twice:
//! - `ur021_*`: C1 holds dirty caps on f and a second C1 lock owner has a
//!   parked blocking flock wait on f (the defect case).
//! - `control_*`: the same, but C1 has no parked lock wait (it only holds
//!   the flock).
//! Both variants assert the same correct (C++-equivalent) outcome. The
//! controls pass at HEAD, so the parked lock wait is the only difference.

mod common;
use common::*;
use engine::caps::cap_string;
use engine::consts::*;
use engine::*;

/// Bytes that C1 wrote under Fw and has not flushed yet.
const WRITTEN: u64 = 4096;
/// The size of C2's truncate.
const TRUNC_TO: u64 = 10;
/// The mode of C2's chmod.
const C2_MODE: u32 = 0o640;
/// The mode of C1's earlier local chmod, buffered under Ax.
const C1_MODE: u32 = 0o600;

fn permit() -> Option<RecordPermit> {
    Some(RecordPermit {
        max_record_bytes: 16 << 20,
    })
}

fn key(e: &Engine<MemJournal>, client: ClientId) -> SessionKey {
    SessionKey {
        client,
        incarnation: e.session(client).unwrap().epoch,
    }
}

fn commit(e: &mut Engine<MemJournal>) -> EngineStep {
    let seq = e.journal().last_seq();
    e.journal_mut().commit_all();
    e.journal_event(JournalEvent::Committed(seq))
}

/// Run the step state machine until it waits for input (as the daemon does).
fn drive(e: &mut Engine<MemJournal>, mut step: EngineStep) -> Vec<Effect> {
    let mut effects = Vec::new();
    for _ in 0..256 {
        effects.extend(step.effects);
        step = match step.state {
            StepState::NeedsAdmission => e.step(None, permit()).unwrap(),
            StepState::WaitingCommit(_) => commit(e),
            StepState::Idle | StepState::WaitingInput => return effects,
            StepState::Failed => panic!("engine failed"),
        };
    }
    panic!("step did not drain");
}

fn request(e: &mut Engine<MemJournal>, client: ClientId, request: Request) -> Vec<Effect> {
    let step = e
        .step(
            Some(EngineInput::Request {
                key: key(e, client),
                request,
            }),
            permit(),
        )
        .unwrap();
    drive(e, step)
}

fn cap_update(e: &mut Engine<MemJournal>, client: ClientId, update: CapUpdate) -> Vec<Effect> {
    let step = e
        .step(
            Some(EngineInput::CapUpdate {
                key: key(e, client),
                update,
            }),
            permit(),
        )
        .unwrap();
    drive(e, step)
}

fn flock(tid: u64, file: Ino, owner: u64, pid: u64, wait: bool) -> Request {
    Request::new(
        tid,
        Op::SetFileLock {
            path: FilePath::ino(file),
            lock: FileLockArgs {
                rule: CEPH_LOCK_FLOCK,
                ltype: CEPH_LOCK_EXCL,
                owner: 1 << 63 | owner,
                pid,
                start: 0,
                length: 0,
                wait,
            },
        },
    )
}

/// The plain revoke ack of a well-behaved client (no dirty metadata).
fn plain_ack(msg: &CapMessage) -> CapUpdate {
    CapUpdate {
        op: CEPH_CAP_OP_UPDATE,
        ino: msg.ino,
        cap_id: msg.cap_id,
        seq: msg.seq,
        issue_seq: msg.issue_seq,
        mseq: msg.mseq,
        caps: msg.caps,
        wanted: msg.wanted,
        ..Default::default()
    }
}

/// Cap messages to `client`: op, seq, caps, and the size fields they carry.
fn describe(eff: &[Effect], client: ClientId) -> String {
    let v: Vec<String> = caps_to(eff, client)
        .iter()
        .map(|m| match &m.inode {
            Some(i) => format!(
                "{}(seq {}, {}, size {}, truncate_seq {})",
                m.op_name(),
                m.seq,
                cap_string(m.caps),
                i.size,
                i.truncate_seq
            ),
            None => format!(
                "{}(seq {}, dirty {}, flush_tid {})",
                m.op_name(),
                m.seq,
                cap_string(m.dirty),
                m.flush_tid
            ),
        })
        .collect();
    if v.is_empty() {
        "-".to_string()
    } else {
        v.join(", ")
    }
}

/// Number of OSD truncate jobs started for `ino`.
fn truncate_jobs(eff: &[Effect], ino: Ino) -> usize {
    eff.iter()
        .filter(|e| match e {
            Effect::Lifecycle(j) => j.ino == ino && matches!(j.kind, LifecycleKind::Truncate { .. }),
            Effect::TruncateData(t) => t.ino == ino,
            _ => false,
        })
        .count()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Probe {
    /// C2: `truncate -s 10 f` (SETATTR size, FileXlock hold).
    Truncate,
    /// C2: `chmod 640 f` (SETATTR mode, AuthXlock hold).
    Chmod,
    /// C2: `stat f` (GETATTR, FileRead hold).
    Stat,
}

struct Outcome {
    /// C2's reply came with C2's own request, before C1 answered the REVOKE.
    replied_before_flush: bool,
    reply: Reply,
    /// The inode after everything settled (all records committed).
    core: engine::inode::InodeCore,
    trace: Vec<String>,
}

fn run(probe: Probe, lock_wait: bool) -> Outcome {
    let mut trace = Vec::new();
    let mut fs = Fs::new();
    // Node A (C1) creates f O_RDWR and is the loner: Fx Fw Fb and Ax.
    let f = fs.create(C1, ROOT, "f", CEPH_O_RDWR).unwrap();
    assert_eq!(
        fs.issued(f, C1) & (FX | FW | FB | AX),
        FX | FW | FB | AX,
        "C1 is the exclusive writer of f"
    );
    let base = fs.tid + 10;
    // Process P1 on node A holds flock(f).
    let eff = request(&mut fs.e, C1, flock(base, f, 1, 11, false));
    assert_eq!(reply_for(&eff, C1, base).unwrap().result, 0);
    if lock_wait {
        // Process P2 on node A blocks in flock(f): the wait is parked.
        let eff = request(&mut fs.e, C1, flock(base + 1, f, 2, 22, true));
        assert!(reply_for(&eff, C1, base + 1).is_none());
        assert!(fs.e.has_file_lock_wait());
    }
    // Node A has buffered metadata that it has not flushed yet:
    // Truncate/Stat: P1 appended WRITTEN bytes (dirty Fw, client size WRITTEN).
    // Chmod: a local chmod C1_MODE under Ax (dirty Ax).
    let before = fs.stat(f);
    let c1_cap = fs.e.cap(f, C1).unwrap().clone();
    trace.push(format!(
        "{probe:?} lock_wait={lock_wait}: C1 issued {} on f, committed size {} mode {:o}",
        cap_string(c1_cap.issued()),
        before.size,
        before.mode & 0o7777
    ));

    // Node B (C2) runs its request on f.
    let tid = base + 2;
    let op = match probe {
        Probe::Truncate => Op::Setattr {
            path: FilePath::ino(f),
            args: SetattrArgs {
                mask: CEPH_SETATTR_SIZE,
                size: TRUNC_TO,
                ..Default::default()
            },
        },
        Probe::Chmod => Op::Setattr {
            path: FilePath::ino(f),
            args: SetattrArgs {
                mask: CEPH_SETATTR_MODE,
                mode: C2_MODE,
                ..Default::default()
            },
        },
        Probe::Stat => Op::Getattr {
            path: FilePath::ino(f),
            mask: CEPH_STAT_CAP_INODE_ALL,
        },
    };
    let eff = request(
        &mut fs.e,
        C2,
        Request::new(tid, op).with_stamp(ts(9500)),
    );
    let rv: Vec<CapMessage> = revokes(&eff)
        .into_iter()
        .filter(|m| m.client == C1 && m.ino == f)
        .collect();
    assert_eq!(rv.len(), 1, "C2's request revokes C1's caps on f: {eff:#?}");
    let early = reply_for(&eff, C2, tid).cloned();
    trace.push(format!(
        "  C2 request: REVOKE to C1 keeps {}; C2 reply before C1's ack: {}",
        cap_string(rv[0].caps),
        match &early {
            Some(r) => format!(
                "YES (result {}, size {}, mode {:o})",
                r.result,
                r.target.as_ref().map_or(0, |t| t.size),
                r.target.as_ref().map_or(0, |t| t.mode & 0o7777)
            ),
            None => "no (waits)".to_string(),
        }
    ));
    trace.push(format!(
        "  messages to C1 from C2's request, in effect order: {}",
        describe(&eff, C1)
    ));

    // Node A answers the REVOKE. The kernel client handles the REVOKE before
    // any later TRUNC (one ordered session) and flushes the dirty metadata of
    // the revoked caps with the ack.
    let mut m = CapUpdate {
        op: CEPH_CAP_OP_UPDATE,
        ino: f,
        cap_id: rv[0].cap_id,
        seq: rv[0].seq,
        issue_seq: rv[0].issue_seq,
        mseq: rv[0].mseq,
        caps: rv[0].caps,
        wanted: c1_cap.wanted(),
        flush_tid: 1,
        oldest_flush_tid: 1,
        ..Default::default()
    };
    match probe {
        Probe::Truncate | Probe::Stat => {
            m.dirty = FW;
            m.size = WRITTEN;
            m.mtime = ts(9400);
            m.ctime = ts(9400);
        }
        Probe::Chmod => {
            m.dirty = AX;
            m.mode = S_IFREG | C1_MODE;
            m.uid = before.uid;
            m.gid = before.gid;
            m.ctime = ts(9400);
        }
    }
    let more = cap_update(&mut fs.e, C1, m);
    let mut all = eff.clone();
    all.extend(more.iter().cloned());
    // Acknowledge any later REVOKE plainly until C2's reply appears.
    let mut todo = revokes(&more);
    let mut rounds = 0;
    while reply_for(&all, C2, tid).is_none() && !todo.is_empty() && rounds < 16 {
        rounds += 1;
        let msg = todo.remove(0);
        let more = cap_update(&mut fs.e, msg.client, plain_ack(&msg));
        todo.extend(revokes(&more));
        all.extend(more);
    }
    let reply = reply_for(&all, C2, tid)
        .unwrap_or_else(|| panic!("no reply for C2 tid {tid}: {all:#?}"))
        .clone();
    let core = fs.stat(f);
    trace.push(format!(
        "  messages to C1 after its flush, in effect order: {}",
        describe(&all[eff.len()..], C1)
    ));
    trace.push(format!(
        "  OSD truncate jobs started for f: {}",
        truncate_jobs(&all, f)
    ));
    trace.push(format!(
        "  after C1's flush: C2 reply result {} size {} mode {:o}; committed size {} mode {:o} truncate_seq {}",
        reply.result,
        reply.target.as_ref().map_or(0, |t| t.size),
        reply.target.as_ref().map_or(0, |t| t.mode & 0o7777),
        core.size,
        core.mode & 0o7777,
        core.truncate_seq
    ));
    Outcome {
        replied_before_flush: early.is_some(),
        reply,
        core,
        trace,
    }
}

fn show(o: &Outcome) {
    for l in &o.trace {
        println!("{l}");
    }
}

fn check_truncate(lock_wait: bool) {
    let o = run(Probe::Truncate, lock_wait);
    show(&o);
    assert!(
        !o.replied_before_flush && o.reply.result == 0 && o.core.size == TRUNC_TO,
        "UR-021 truncate (lock_wait={lock_wait}): C2's SETATTR size {TRUNC_TO} replied before \
         C1 answered the REVOKE: {} (want false). Committed size after C1's dirty-Fw flush: {} \
         (want {TRUNC_TO}, the size of the acknowledged truncate).",
        o.replied_before_flush,
        o.core.size
    );
}

fn check_chmod(lock_wait: bool) {
    let o = run(Probe::Chmod, lock_wait);
    show(&o);
    assert!(
        !o.replied_before_flush && o.reply.result == 0 && o.core.mode & 0o7777 == C2_MODE,
        "UR-021 chmod (lock_wait={lock_wait}): C2's SETATTR mode {C2_MODE:o} replied before C1 \
         answered the REVOKE: {} (want false). Committed mode after C1's dirty-Ax flush: {:o} \
         (want {C2_MODE:o}, the mode of the acknowledged chmod).",
        o.replied_before_flush,
        o.core.mode & 0o7777
    );
}

fn check_stat(lock_wait: bool) {
    let o = run(Probe::Stat, lock_wait);
    show(&o);
    let size = o.reply.target.as_ref().map_or(u64::MAX, |t| t.size);
    assert!(
        !o.replied_before_flush && o.reply.result == 0 && size == WRITTEN,
        "UR-021 stat (lock_wait={lock_wait}): C2's GETATTR replied before C1 answered the \
         REVOKE: {} (want false). Size in C2's reply: {size} (want {WRITTEN}, the size that C1 \
         wrote and flushed with its revoke ack).",
        o.replied_before_flush
    );
}

#[test]
fn ur021_truncate_waits_for_the_flush_of_a_writer_parked_in_setfilelock() {
    check_truncate(true);
}

#[test]
fn ur021_chmod_waits_for_the_flush_of_an_ax_holder_parked_in_setfilelock() {
    check_chmod(true);
}

#[test]
fn ur021_stat_waits_for_the_flush_of_a_writer_parked_in_setfilelock() {
    check_stat(true);
}

#[test]
fn control_truncate_waits_for_the_flush_of_a_writer_without_a_lock_wait() {
    check_truncate(false);
}

#[test]
fn control_chmod_waits_for_the_flush_of_an_ax_holder_without_a_lock_wait() {
    check_chmod(false);
}

#[test]
fn control_stat_waits_for_the_flush_of_a_writer_without_a_lock_wait() {
    check_stat(false);
}
