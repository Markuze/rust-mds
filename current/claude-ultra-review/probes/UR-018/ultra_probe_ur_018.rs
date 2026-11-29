//! UR-018 probe (claude-ultra-review): a pending RecoverSize job on one inode
//! must not park requests on unrelated inodes.
//!
//! Scenario, production step path only:
//! 1. C1 creates /a with O_RDWR, so C1 holds Fw and a durable client range.
//!    C2 creates directory /b. C3 creates directory /d.
//! 2. C1 is closed through `step(CloseSession { kill })`. With `kill: true`
//!    (eviction), cleanup_client_range journals a RecoverSize intent for /a.
//!    With `kill: false` (graceful close), no intent exists. This is the
//!    control.
//! 3. Before LifecycleCompleted, C2 sends GETATTR /b and C3 sends MKDIR /d/e.
//!    Neither request touches /a. C++ Locker::file_recover moves only the
//!    filelock of /a to LOCK_SCAN, so both requests must get a reply.
//! 4. The job completes. Requests that waited for it run.
mod common;
use common::*;
use engine::consts::*;
use engine::*;

fn permit() -> Option<RecordPermit> {
    Some(RecordPermit {
        max_record_bytes: 1 << 20,
    })
}
fn key(e: &Engine<MemJournal>, client: ClientId) -> SessionKey {
    SessionKey {
        client,
        incarnation: e.session(client).unwrap().epoch,
    }
}
fn commit(e: &mut Engine<MemJournal>) -> EngineStep {
    let before = e.journal().last_seq();
    e.journal_mut().commit_all();
    e.journal_event(JournalEvent::Committed(before))
}

/// Result of one input offered to `Engine::step`.
enum Offer {
    /// `step` admitted the input. `effects` holds every effect until the
    /// engine needs new input; the driver commits each record on the way.
    Admitted {
        effects: Vec<Effect>,
        state: StepState,
    },
    /// `step` returned `StepError::Busy` and handed the input back.
    Busy,
    Other(String),
}

impl Offer {
    fn reply(&self, client: ClientId, tid: u64) -> Option<i32> {
        match self {
            Offer::Admitted { effects, .. } => reply_for(effects, client, tid).map(|r| r.result),
            _ => None,
        }
    }
    fn describe(&self, client: ClientId, tid: u64) -> String {
        match self {
            Offer::Admitted { state, .. } => match self.reply(client, tid) {
                Some(result) => format!("admitted, reply result={result}, state={state:?}"),
                None => format!("admitted, NO reply, state={state:?}"),
            },
            Offer::Busy => "refused: StepError::Busy".to_string(),
            Offer::Other(e) => format!("refused: {e}"),
        }
    }
}

/// Offer `input`, then drive commits and owned continuations until the
/// engine waits for new input (what the daemon runtime does).
fn offer(e: &mut Engine<MemJournal>, input: EngineInput) -> Offer {
    let s = match e.step(Some(input), permit()) {
        Ok(s) => s,
        Err(StepError::Busy { .. }) => return Offer::Busy,
        Err(err) => return Offer::Other(err.to_string()),
    };
    let mut effects = s.effects;
    let mut state = s.state;
    for _ in 0..64 {
        if e.uncommitted_records() > 0 {
            let c = commit(e);
            effects.extend(c.effects);
            state = c.state;
            continue;
        }
        if state != StepState::NeedsAdmission {
            break;
        }
        let s = e.step(None, permit()).unwrap();
        effects.extend(s.effects);
        state = s.state;
    }
    Offer::Admitted { effects, state }
}

/// Close a session through production `step` until its terminal receipt.
fn close(e: &mut Engine<MemJournal>, key: SessionKey, kill: bool) -> Vec<Effect> {
    let mut input = Some(EngineInput::CloseSession { key, kill });
    let mut out = Vec::new();
    for _ in 0..64 {
        let s = e.step(input.take(), permit()).unwrap();
        out.extend(s.effects);
        if e.uncommitted_records() > 0 {
            out.extend(commit(e).effects);
        }
        if e.session_cleanup_seq(key).is_some() {
            return out;
        }
    }
    panic!("cleanup did not reach its terminal receipt");
}

fn drain(e: &mut Engine<MemJournal>) -> Vec<Effect> {
    let mut out = Vec::new();
    for _ in 0..64 {
        if e.is_quiescent() {
            return out;
        }
        let s = if e.uncommitted_records() > 0 {
            commit(e)
        } else {
            e.step(None, permit()).unwrap()
        };
        out.extend(s.effects);
    }
    panic!("continuation did not drain");
}

fn getattr(key: SessionKey, tid: u64, ino: Ino) -> EngineInput {
    EngineInput::Request {
        key,
        request: Request::new(
            tid,
            Op::Getattr {
                path: FilePath::ino(ino),
                mask: CEPH_STAT_CAP_INODE_ALL,
            },
        ),
    }
}
fn mkdir(key: SessionKey, tid: u64, parent: Ino, name: &str) -> EngineInput {
    EngineInput::Request {
        key,
        request: Request::new(
            tid,
            Op::Mkdir {
                path: FilePath::child(parent, name),
                mode: 0o755,
                xattrs: XattrMap::new(),
                ino: 0,
            },
        ),
    }
}

#[test]
fn ur018_pending_recover_size_on_a_must_not_park_requests_on_unrelated_inodes() {
    let mut failures = Vec::new();
    for kill in [false, true] {
        let mut fs = Fs::new();
        let a = fs.create(C1, ROOT, "a", CEPH_O_RDWR).unwrap();
        let b = fs.mkdir(C2, ROOT, "b").unwrap();
        let d = fs.mkdir(C3, ROOT, "d").unwrap();
        assert_ne!(fs.issued(a, C1) & FW, 0, "C1 must hold Fw on /a");
        assert!(
            fs.e.inode(a).unwrap().client_ranges.contains_key(&C1),
            "C1 must hold a durable client range on /a"
        );
        fs.e.journal_mut().set_auto_commit(false);
        let c1 = key(&fs.e, C1);
        let c2 = key(&fs.e, C2);
        let c3 = key(&fs.e, C3);

        // Evict (kill) or close (no kill) the writer through production step.
        close(&mut fs.e, c1, kill);
        drain(&mut fs.e);
        let recover: Vec<LifecycleIntent> = fs
            .e
            .pending_jobs()
            .into_iter()
            .filter(|j| matches!(j.kind, LifecycleKind::RecoverSize { .. }))
            .collect();
        if kill {
            assert_eq!(recover.len(), 1, "eviction must journal one RecoverSize");
            assert_eq!(recover[0].ino, a, "the RecoverSize job is for /a only");
        } else {
            assert!(recover.is_empty(), "graceful close must not journal RecoverSize");
        }

        // Before LifecycleCompleted: requests that do not touch /a.
        let read = offer(&mut fs.e, getattr(c2, 900, b));
        let blocker = fs.e.parked_blocker_summary();
        let write = offer(&mut fs.e, mkdir(c3, 901, d, "e"));
        println!(
            "kill={kill}: /a is ino {a:#x}; eligible RecoverSize jobs on inodes {:x?}",
            recover.iter().map(|j| j.ino).collect::<Vec<_>>()
        );
        println!(
            "kill={kill}: C2 GETATTR /b (ino {b:#x}) before completion: {}",
            read.describe(C2, 900)
        );
        println!("kill={kill}: parked_blocker_summary after GETATTR: {blocker:?}");
        println!(
            "kill={kill}: C3 MKDIR /d/e (parent ino {d:#x}) before completion: {}",
            write.describe(C3, 901)
        );
        if read.reply(C2, 900) != Some(0) {
            failures.push(format!(
                "kill={kill}: GETATTR on unrelated /b got no reply while RecoverSize for /a \
                 is pending ({}; blocker {blocker:?})",
                read.describe(C2, 900)
            ));
        }
        if write.reply(C3, 901) != Some(0) {
            failures.push(format!(
                "kill={kill}: MKDIR /d/e got no reply while RecoverSize for /a is pending ({})",
                write.describe(C3, 901)
            ));
        }

        // Complete the probe of /a. Show that the job was the only blocker.
        if kill {
            let done = offer(
                &mut fs.e,
                EngineInput::LifecycleCompleted {
                    id: recover[0].id,
                    result: LifecycleResult::Recovered {
                        size: 0,
                        mtime: Timestamp::new(9000, 0),
                    },
                },
            );
            let mut after = match &done {
                Offer::Admitted { effects, .. } => effects.clone(),
                _ => panic!("LifecycleCompleted refused: {}", done.describe(C2, 900)),
            };
            after.extend(drain(&mut fs.e));
            println!(
                "kill={kill}: after LifecycleCompleted committed: C2 GETATTR /b reply={:?}, \
                 jobs left={}",
                reply_for(&after, C2, 900).map(|r| r.result),
                fs.e.pending_jobs().len()
            );
            let retry = offer(&mut fs.e, mkdir(c3, 901, d, "e"));
            println!(
                "kill={kill}: C3 MKDIR /d/e resent after completion: {}",
                retry.describe(C3, 901)
            );
        }
    }
    assert!(
        failures.is_empty(),
        "UR-018: a RecoverSize job on /a blocked requests on other inodes:\n{}",
        failures.join("\n")
    );
}

/// Variant: a second writer of /a (C2) has not acknowledged its Fw revoke.
/// The RecoverSize job is durable but not eligible (durable.rs:813-822), so
/// the daemon has no probe to run. Requests on unrelated inodes still park
/// until C2 answers or is evicted.
#[test]
fn ur018_ineligible_recover_size_job_still_parks_unrelated_requests() {
    let mut fs = Fs::new();
    let a = fs.create(C1, ROOT, "a", CEPH_O_RDWR).unwrap();
    fs.open(C2, a, CEPH_O_RDWR).unwrap();
    fs.settle(&fs.last.clone());
    let b = fs.mkdir(C3, ROOT, "b").unwrap();
    assert_ne!(fs.issued(a, C2) & FW, 0, "C2 must hold Fw on /a");
    fs.e.journal_mut().set_auto_commit(false);
    let c1 = key(&fs.e, C1);
    let c2 = key(&fs.e, C2);
    let c3 = key(&fs.e, C3);
    let mut eff = close(&mut fs.e, c1, true);
    eff.extend(drain(&mut fs.e));
    let job = fs
        .e
        .journal()
        .records()
        .iter()
        .flat_map(|(_, r)| r.lifecycle_intents.iter())
        .find(|j| j.ino == a && matches!(j.kind, LifecycleKind::RecoverSize { .. }))
        .cloned()
        .expect("eviction must journal RecoverSize for /a");
    assert!(fs.e.lifecycle_intent(job.id).is_some(), "the job is live");
    assert!(
        fs.e.pending_jobs().is_empty(),
        "C2 still holds Fw on /a, so no probe is eligible"
    );
    let rv = revokes(&eff)
        .into_iter()
        .find(|m| m.ino == a && m.client == C2)
        .expect("C2 must get an Fw revoke on /a");

    let read = offer(&mut fs.e, getattr(c3, 900, b));
    println!(
        "ineligible job {:?} on /a, pending_jobs()={}: C3 GETATTR /b: {}; blocker {:?}",
        job.id,
        fs.e.pending_jobs().len(),
        read.describe(C3, 900),
        fs.e.parked_blocker_summary()
    );
    let parked = read.reply(C3, 900).is_none();

    // C2 answers the revoke. Only then can the daemon run the probe.
    let cap = fs.e.cap(a, C2).unwrap().clone();
    let ack = offer(
        &mut fs.e,
        EngineInput::CapUpdate {
            key: c2,
            update: CapUpdate {
                op: CEPH_CAP_OP_UPDATE,
                ino: a,
                cap_id: cap.cap_id,
                seq: rv.seq,
                issue_seq: rv.issue_seq,
                caps: rv.caps,
                wanted: rv.wanted,
                ..Default::default()
            },
        },
    );
    let mut after = match &ack {
        Offer::Admitted { effects, .. } => effects.clone(),
        _ => panic!("cap ack refused: {}", ack.describe(C3, 900)),
    };
    println!(
        "after C2 ack: pending_jobs()={}, C3 GETATTR /b reply={:?}",
        fs.e.pending_jobs().len(),
        reply_for(&after, C3, 900).map(|r| r.result)
    );
    if let Offer::Admitted { effects, .. } = offer(
        &mut fs.e,
        EngineInput::LifecycleCompleted {
            id: job.id,
            result: LifecycleResult::Recovered {
                size: 0,
                mtime: Timestamp::new(9000, 0),
            },
        },
    ) {
        after.extend(effects);
    }
    after.extend(drain(&mut fs.e));
    println!(
        "after LifecycleCompleted: C3 GETATTR /b reply={:?}",
        reply_for(&after, C3, 900).map(|r| r.result)
    );
    assert!(
        !parked,
        "UR-018: GETATTR on unrelated /b parked behind an ineligible RecoverSize job on /a \
         ({}; the daemon had no probe to run)",
        read.describe(C3, 900)
    );
}
