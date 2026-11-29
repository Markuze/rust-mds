//! UR-017 probe (claude-ultra-review, HEAD 57c30b3).
//!
//! The engine compares `JournalRecord::size_bound()` with the record permit
//! only in `Engine::submit`, after the operation has changed in-memory state
//! (crates/engine/src/engine/mod.rs:1496-1505). An excess latches
//! `JournalError::RecordTooLarge`. The daemon fail-stops the rank on that
//! state (crates/mds/src/server/runtime.rs:744-748).
//!
//! Every probe uses the daemon bound for the permit and for
//! `EngineConfig::max_record_bytes`. Every probe asserts the correct
//! behaviour: the engine stays healthy, the client gets a reply, and an error
//! reply leaves no record and no in-memory change.

mod common;
use common::*;
use engine::consts::*;
use engine::*;

const KEY: SessionKey = SessionKey {
    client: C1,
    incarnation: 1,
};

/// `store::Limits::default().max_record_bytes` (1 << 20,
/// crates/store/src/stable.rs:227) minus `store::framing::OVERHEAD` (108,
/// crates/store/src/framing.rs:10-11). The daemon hands this value out as the
/// permit (crates/mds/src/journal.rs:33,72) and sets it as
/// `EngineConfig::max_record_bytes` (crates/mds/src/server/runtime.rs:304).
const DAEMON_BODY: usize = (1 << 20) - 108;

/// The result of one stepped request.
#[derive(Debug)]
struct Outcome {
    state: StepState,
    failure: Option<JournalError>,
    reply: Option<i32>,
    /// (inode images, size_bound) of each record submitted for the request.
    records: Vec<(usize, usize)>,
}

struct Probe {
    e: Engine<MemJournal>,
    body: usize,
    tid: u64,
    now: u32,
}

fn cfg(body: usize) -> EngineConfig {
    let mut c = config();
    c.max_record_bytes = body;
    c
}

impl Probe {
    fn new(body: usize) -> Probe {
        let mut e = Engine::new(cfg(body), MemJournal::manual());
        e.journal_mut().commit_all();
        e.journal_event(JournalEvent::Committed(1));
        e.install_session_key(KEY).unwrap();
        Probe {
            e,
            body,
            tid: 0,
            now: 0,
        }
    }

    /// A replacement engine: restore the checkpoint, reconnect C1 without
    /// caps, and release recovery controls.
    fn restored(cp: EngineCheckpoint, body: usize, tid: u64, now: u32) -> Probe {
        let e = Engine::restore(cfg(body), MemJournal::at_seq(cp.covered_seq, false), cp).unwrap();
        let mut p = Probe { e, body, tid, now };
        assert_eq!(p.e.session(C1).unwrap().epoch, KEY.incarnation);
        p.e.reconnect_chunk(KEY, &[], &[], false).unwrap();
        let step = p.e.finish_reconnect(&[KEY]).unwrap();
        p.settle(step);
        let step = p
            .e
            .step(Some(EngineInput::RecoveryControlsDrained), p.permit())
            .unwrap();
        p.settle(step);
        assert!(!p.e.is_failed());
        p
    }

    fn permit(&self) -> Option<RecordPermit> {
        Some(RecordPermit {
            max_record_bytes: self.body,
        })
    }

    /// A request with the next tid and a later stamp. The daemon fills zero
    /// stamps; rctime propagation depends on them.
    fn input(&mut self, op: Op) -> (u64, EngineInput) {
        self.tid += 1;
        self.now += 1;
        let request = Request::new(self.tid, op).with_stamp(Timestamp::new(2000 + self.now, 0));
        (self.tid, EngineInput::Request { key: KEY, request })
    }

    fn commit(&mut self) -> EngineStep {
        self.e.journal_mut().commit_all();
        let seq = self.e.journal().last_seq();
        self.e.journal_event(JournalEvent::Committed(seq))
    }

    /// Commit and admit until the engine stops. Return all effects.
    fn settle(&mut self, mut step: EngineStep) -> (Vec<Effect>, StepState) {
        let mut out = Vec::new();
        for _ in 0..10_000 {
            out.extend(step.effects);
            step = match step.state {
                StepState::NeedsAdmission => self.e.step(None, self.permit()).unwrap(),
                StepState::WaitingCommit(_) => self.commit(),
                state => return (out, state),
            };
        }
        panic!("the engine did not settle");
    }

    /// Step one input under the permit and report the result.
    fn step(&mut self, tid: u64, input: EngineInput) -> Outcome {
        let before = self.e.journal().last_seq();
        let first = self.e.step(Some(input), self.permit()).unwrap();
        let (effects, state) = self.settle(first);
        Outcome {
            state,
            failure: self.e.failure(),
            reply: reply_for(&effects, C1, tid).map(|r| r.result),
            records: self
                .e
                .journal()
                .records()
                .iter()
                .filter(|(seq, _)| *seq > before)
                .map(|(_, r)| (r.inodes.len(), r.size_bound()))
                .collect(),
        }
    }

    fn run(&mut self, op: Op) -> Outcome {
        let (tid, input) = self.input(op);
        self.step(tid, input)
    }

    /// A setup request that must succeed.
    fn ok(&mut self, op: Op) {
        let o = self.run(op);
        assert_eq!(o.reply, Some(0), "setup request did not succeed: {o:?}");
    }

    fn mkdir(&mut self, parent: Ino, name: &str) -> Ino {
        self.ok(mkdir_op(parent, name));
        self.e.lookup_name(parent, name.as_bytes()).unwrap()
    }

    fn create(&mut self, parent: Ino, name: &str) -> Ino {
        self.ok(Op::Create {
            path: FilePath::child(parent, name),
            flags: CEPH_O_CREAT | CEPH_O_RDWR,
            mode: 0o644,
            layout: LayoutOverride::default(),
            xattrs: XattrMap::new(),
            ino: 0,
        });
        self.e.lookup_name(parent, name.as_bytes()).unwrap()
    }

    /// Release C1's caps on `inos` (MClientCapRelease). The creator's cap
    /// would otherwise block the XattrXlock of a later SETXATTR.
    fn release_caps(&mut self, inos: &[Ino]) {
        let items: Vec<CapReleaseItem> = inos
            .iter()
            .filter_map(|ino| {
                self.e.cap(*ino, C1).map(|cap| CapReleaseItem {
                    ino: *ino,
                    cap_id: cap.cap_id,
                    mseq: cap.mseq,
                    issue_seq: cap.last_issue,
                })
            })
            .collect();
        let step = self
            .e
            .step(Some(EngineInput::CapRelease { key: KEY, items }), self.permit())
            .unwrap();
        let (_, state) = self.settle(step);
        assert_ne!(state, StepState::Failed);
    }
}

fn mkdir_op(parent: Ino, name: &str) -> Op {
    Op::Mkdir {
        path: FilePath::child(parent, name),
        mode: 0o755,
        xattrs: XattrMap::new(),
        ino: 0,
    }
}

fn setxattr_op(ino: Ino, name: &[u8], value: Vec<u8>) -> Op {
    Op::Setxattr {
        path: FilePath::ino(ino),
        name: name.to_vec(),
        value,
        flags: 0,
    }
}

/// Violations of the correct behaviour for one client request. `changed`
/// describes the in-memory change that the request made, if any.
fn violations(label: &str, o: &Outcome, body: usize, changed: Option<String>) -> Vec<String> {
    let mut v = Vec::new();
    if o.state == StepState::Failed || o.failure.is_some() {
        v.push(format!(
            "{label}: the engine failed (step state {:?}, failure {:?}). The daemon fail-stops \
             the rank on this state (crates/mds/src/server/runtime.rs:744-748)",
            o.state, o.failure
        ));
    }
    match o.reply {
        None => v.push(format!("{label}: the client got no reply")),
        Some(r) if r < 0 && !o.records.is_empty() => v.push(format!(
            "{label}: error reply {r}, but {} record(s) were submitted",
            o.records.len()
        )),
        _ => {}
    }
    for (images, bound) in &o.records {
        if *bound > body {
            v.push(format!(
                "{label}: a submitted record has size_bound {bound} > permit {body} \
                 ({images} images)"
            ));
        }
    }
    if o.records.is_empty()
        && let Some(c) = changed
    {
        v.push(format!(
            "{label}: no record was submitted, but in-memory state changed: {c}"
        ));
    }
    v
}

fn report(v: &[String]) {
    assert!(v.is_empty(), "UR-017 defect:\n - {}", v.join("\n - "));
}

const SUBVOLUME: &[u8] = b"ceph.dir.subvolume";

/// Trigger 1 (client with the 'p' MDS cap): SETXATTR ceph.dir.subvolume=1
/// on a directory with 300 files. Adoption images every primary descendant
/// in one record (crates/engine/src/engine/ops_xattr.rs:363-371).
#[test]
fn ur017_subvolume_adoption_of_300_files_must_reply_not_fail_the_engine() {
    // Control 1: under the engine default bound (16 MiB) the same adoption
    // succeeds. Its record bound is larger than the daemon permit.
    let mut big = Probe::new(16 << 20);
    let v = big.mkdir(ROOT, "v");
    for n in 0..300 {
        big.create(v, &format!("f{n}"));
    }
    let o = big.run(setxattr_op(v, SUBVOLUME, b"1".to_vec()));
    println!("UR-017 control 1 (16 MiB bound): adopt /v with 300 files -> {o:?}");
    assert_eq!(o.reply, Some(0));
    let (images, bound) = *o.records.last().unwrap();
    println!(
        "UR-017 control 1: adoption record has {images} images, size_bound {bound} bytes; \
         daemon permit {DAEMON_BODY} bytes"
    );
    assert!(bound > DAEMON_BODY);

    // Control 2: under the daemon bound, adoption of /w with 200 files fits.
    let mut p = Probe::new(DAEMON_BODY);
    let w = p.mkdir(ROOT, "w");
    for n in 0..200 {
        p.create(w, &format!("f{n}"));
    }
    let o = p.run(setxattr_op(w, SUBVOLUME, b"1".to_vec()));
    println!("UR-017 control 2 (daemon bound): adopt /w with 200 files -> {o:?}");
    assert_eq!(o.reply, Some(0));
    assert!(!p.e.is_failed());

    // Probe: under the daemon bound, adoption of /v with 300 files.
    let v = p.mkdir(ROOT, "v");
    let mut inos = vec![v];
    for n in 0..300 {
        inos.push(p.create(v, &format!("f{n}")));
    }
    let checkpoint = p.e.checkpoint().unwrap();
    let before: Vec<(Ino, u64, Ino)> = inos
        .iter()
        .map(|i| {
            let c = p.e.inode(*i).unwrap();
            (*i, c.version, c.stable_subvolume_id)
        })
        .collect();
    assert!(before.iter().all(|(_, _, sid)| *sid == 0));
    let seq = p.e.journal().last_seq();
    let (tid, input) = p.input(setxattr_op(v, SUBVOLUME, b"1".to_vec()));
    let o = p.step(tid, input.clone());
    println!("UR-017 probe (daemon bound): adopt /v with 300 files -> {o:?}");
    let changed_inos = before
        .iter()
        .filter(|(i, ver, sid)| {
            let c = p.e.inode(*i).unwrap();
            c.version != *ver || c.stable_subvolume_id != *sid
        })
        .count();
    let stamped = before
        .iter()
        .filter(|(i, _, _)| p.e.inode(*i).unwrap().stable_subvolume_id == v)
        .count();
    let flag = p
        .e
        .inode(v)
        .unwrap()
        .snaprealm
        .as_ref()
        .is_some_and(|r| r.subvolume);
    println!(
        "UR-017 probe: journal last_seq {seq} -> {}; in memory {changed_inos} of {} inodes \
         changed, {stamped} carry stable_subvolume_id {v:#x}, /v subvolume flag {flag}",
        p.e.journal().last_seq(),
        before.len()
    );
    let changed = (changed_inos > 0 || flag).then(|| {
        format!(
            "{changed_inos} of {} inodes (/v and its 300 files) have a new version or \
             stable_subvolume_id ({stamped} now carry {v:#x}), and /v subvolume flag = {flag}",
            before.len()
        )
    });
    let mut v = violations("adoption of /v (300 files)", &o, DAEMON_BODY, changed);

    // The client resends the unanswered request to the replacement rank.
    let mut r = Probe::restored(checkpoint, DAEMON_BODY, p.tid, p.now);
    let o2 = r.step(tid, input);
    println!("UR-017 probe: resend of the same tid to a restored engine -> {o2:?}");
    if o2.state == StepState::Failed || o2.failure.is_some() {
        v.push(format!(
            "resend of tid {tid} to a restored engine: the engine fails again (failure {:?}). \
             Each replacement rank fail-stops on the client's resend",
            o2.failure
        ));
    }
    report(&v);
}

/// Trigger 2 (any client with rw): MKDIR at depth 254. Every create images
/// all ancestors up to / (propagate_rstat, crates/engine/src/engine/ops_ns.rs:31-41).
#[test]
fn ur017_mkdir_at_depth_254_must_reply_not_fail_the_engine() {
    let mut p = Probe::new(DAEMON_BODY);
    let mut dir = ROOT;
    // Control: depths 1..=253 fit under the daemon bound.
    for _ in 1..=253 {
        dir = p.mkdir(dir, "d");
    }
    let o = p.run(mkdir_op(dir, "d"));
    println!("UR-017 probe (daemon bound): MKDIR at depth 254 -> {o:?}");
    let changed = p
        .e
        .lookup_name(dir, b"d")
        .map(|ino| format!("the new directory {ino:#x} is linked at depth 254"));
    report(&violations("MKDIR at depth 254", &o, DAEMON_BODY, changed));
}

/// Trigger 3 (any client with rw): 64 KiB of user xattrs on each of 15
/// nested directories. A SETXATTR images its ancestors through bump_rctime
/// (crates/engine/src/engine/ops_xattr.rs:146-147), with their full xattrs.
#[test]
fn ur017_setxattr_64k_on_the_15th_nested_dir_must_reply_not_fail_the_engine() {
    const NAME: &[u8] = b"user.x";
    let mut p = Probe::new(DAEMON_BODY);
    let mut dirs = Vec::new();
    let mut dir = ROOT;
    for n in 1..=15 {
        dir = p.mkdir(dir, &format!("x{n}"));
        dirs.push(dir);
    }
    p.release_caps(&dirs);
    // name + value = MDS_MAX_XATTR_SIZE (65,536): the largest allowed value.
    let value = vec![b'v'; MDS_MAX_XATTR_SIZE as usize - NAME.len()];
    // Control: the first 14 SETXATTRs fit under the daemon bound.
    for d in &dirs[..14] {
        p.ok(setxattr_op(*d, NAME, value.clone()));
    }
    let o = p.run(setxattr_op(dirs[14], NAME, value));
    println!("UR-017 probe (daemon bound): 64 KiB SETXATTR on depth 15 -> {o:?}");
    let changed = p.e.inode(dirs[14]).unwrap().xattrs.contains_key(NAME).then(|| {
        format!(
            "directory {:#x} at depth 15 holds the new 64 KiB xattr",
            dirs[14]
        )
    });
    report(&violations(
        "64 KiB SETXATTR at depth 15",
        &o,
        DAEMON_BODY,
        changed,
    ));
}
