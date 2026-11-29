//! Probe for canonical issue UR-005 (claude-ultra-review, HEAD 57c30b3).
//!
//! `op_setattr` (src/engine/ops_attr.rs:140-153) applies CEPH_SETATTR_SIZE to
//! every inode type. For a directory it commits `size != 0`, which the checked
//! loader rejects as "directory fields" (src/engine/durable.rs:265), or a
//! Truncate job that copies the directory's `FileLayout::none()`, which the
//! loader rejects as "truncate job" (src/engine/durable.rs:495).
//!
//! The tests assert the correct behaviour: SIZE on a directory fails with
//! EISDIR and journals no record, and every state that the engine commits
//! passes checked restore and checked replay. A regular-file control shows
//! that the restore and replay path of the harness works.
mod common;
use common::*;
use engine::consts::*;
use engine::*;

#[derive(Debug)]
struct Outcome {
    /// SETATTR result; on success, the size that the reply target reports.
    reply: Result<u64, Errno>,
    /// Records that the SETATTR journaled: kind, (ino, S_IFMT bits, size), intents.
    records: Vec<String>,
    /// Size of the target in the live engine after the SETATTR.
    live_size: u64,
    /// `Engine::restore` of the checkpoint taken after the SETATTR.
    restore: Result<(), RestoreError>,
    /// `Engine::replay_record` of the new records over the checkpoint taken before.
    replay: Result<(), RestoreError>,
}

fn setattr_size(fs: &mut Fs, ino: Ino, size: u64, old_size: u64) -> Outcome {
    let before = fs.e.checkpoint().expect("engine drained before SETATTR");
    let reply = fs
        .try_call(
            C1,
            Op::Setattr {
                path: FilePath::ino(ino),
                args: SetattrArgs {
                    mask: CEPH_SETATTR_SIZE,
                    size,
                    old_size,
                    ..Default::default()
                },
            },
        )
        .map(|r| r.target.map_or(u64::MAX, |t| t.size));
    let new: Vec<(JournalSeq, JournalRecord)> = fs
        .e
        .journal()
        .records()
        .iter()
        .filter(|(seq, _)| *seq > before.covered_seq)
        .cloned()
        .collect();
    let records = new
        .iter()
        .map(|(seq, r)| {
            format!(
                "seq {seq} {:?}: inodes {:?}, intents {:?}",
                r.kind,
                r.inodes
                    .iter()
                    .map(|i| (i.ino, i.mode & S_IFMT, i.size))
                    .collect::<Vec<_>>(),
                r.lifecycle_intents
                    .iter()
                    .map(|j| &j.kind)
                    .collect::<Vec<_>>()
            )
        })
        .collect();
    let live_size = fs.stat(ino).size;
    // Engine::checkpoint() exports the live state without validation.
    let after = fs.e.checkpoint().expect("engine drained after SETATTR");
    let restore =
        Engine::restore(config(), MemJournal::at_seq(after.covered_seq, false), after).map(|_| ());
    let mut e = Engine::restore(config(), MemJournal::at_seq(before.covered_seq, false), before)
        .expect("checkpoint taken before the SETATTR restores");
    let replay = new.iter().try_for_each(|(seq, r)| e.replay_record(*seq, r));
    Outcome {
        reply,
        records,
        live_size,
        restore,
        replay,
    }
}

fn assert_refused(case: &str, o: &Outcome) {
    eprintln!("UR-005 {case}: {o:#?}");
    assert!(
        o.restore.is_ok(),
        "UR-005 {case}: Engine::restore rejects the checkpoint of the committed state: {:?}",
        o.restore
    );
    assert!(
        o.replay.is_ok(),
        "UR-005 {case}: Engine::replay_record rejects the committed Setattr record: {:?}",
        o.replay
    );
    assert_eq!(
        o.reply,
        Err(Errno::EISDIR),
        "UR-005 {case}: SETATTR SIZE on a directory must fail with EISDIR"
    );
    assert!(
        o.records.is_empty(),
        "UR-005 {case}: a refused SETATTR must journal no record: {:?}",
        o.records
    );
    assert_eq!(o.live_size, 0, "UR-005 {case}: directory size must stay 0");
}

/// libcephfs `ceph_truncate(cmount, "/d", 1)`: old_size 0, size 1.
#[test]
fn ur005_setattr_size_grow_on_directory() {
    let mut fs = Fs::new();
    let d = fs.mkdir(C1, ROOT, "d").unwrap();
    let o = setattr_size(&mut fs, d, 1, 0);
    assert_refused("grow /d size=1 old_size=0", &o);
}

/// Raw-wire SETATTR with old_size > size on a directory without its own layout.
#[test]
fn ur005_setattr_size_shrink_on_directory() {
    let mut fs = Fs::new();
    let d = fs.mkdir(C1, ROOT, "d").unwrap();
    let o = setattr_size(&mut fs, d, 0, 1);
    assert_refused("shrink /d size=0 old_size=1", &o);
}

/// The root directory passes the private-inode check (ops_attr.rs:67).
#[test]
fn ur005_setattr_size_grow_on_root() {
    let mut fs = Fs::new();
    let o = setattr_size(&mut fs, ROOT, 1, 0);
    assert_refused("grow / size=1 old_size=0", &o);
}

/// The root has default_layout() (engine/mod.rs:333), so its Truncate job is
/// loadable. The SETATTR still must fail with EISDIR.
#[test]
fn ur005_setattr_size_shrink_on_root() {
    let mut fs = Fs::new();
    let o = setattr_size(&mut fs, ROOT, 0, 1);
    assert_refused("shrink / size=0 old_size=1", &o);
}

/// Control: the same requests on a regular file succeed and stay loadable.
#[test]
fn ur005_control_setattr_size_on_regular_file() {
    for (size, old_size) in [(1, 0), (0, 1)] {
        let mut fs = Fs::new();
        let f = fs.mkfile(C1, ROOT, "f").unwrap();
        let o = setattr_size(&mut fs, f, size, old_size);
        eprintln!("UR-005 control file size={size} old_size={old_size}: {o:#?}");
        assert_eq!(o.reply, Ok(size));
        assert_eq!(o.records.len(), 1, "{:?}", o.records);
        assert!(o.restore.is_ok(), "{:?}", o.restore);
        assert!(o.replay.is_ok(), "{:?}", o.replay);
    }
}
