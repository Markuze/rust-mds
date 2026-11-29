//! Subtree shards stage 2: an engine for a shard above 0 restores a state
//! without the file system root (`current/subtree-shards.md` section 2).

mod common;

use common::{C1, Fs, ROOT};
use engine::journal::{InodeLocation, MemJournal};
use engine::types::*;
use engine::{
    Engine, EngineCheckpoint, EngineConfig, EngineInput, Op, RecordPermit, RestoreError,
    SetattrArgs,
};

fn config(shard: u64) -> EngineConfig {
    EngineConfig {
        shard,
        ..EngineConfig::default()
    }
}

fn restore(shard: u64, cp: EngineCheckpoint) -> Result<Engine<MemJournal>, RestoreError> {
    let seq = cp.covered_seq;
    Engine::restore(config(shard), MemJournal::at_seq(seq, true), cp)
}

/// `/d/sub/f` in shard 0, then cut at `d`: the state of the shard that owns
/// `d`. Its allocator is empty, as `create_stream` writes it.
fn subtree() -> (EngineCheckpoint, Ino, Ino) {
    let mut fs = Fs::new();
    let d = fs.mkdir(C1, ROOT, "d").unwrap();
    let sub = fs.mkdir(C1, d, "sub").unwrap();
    fs.mkfile(C1, sub, "f").unwrap();
    let mut cp = fs.e.checkpoint().unwrap();
    cp.inodes.retain(|i| i.core.ino != ROOT);
    cp.sessions.clear();
    cp.ino_alloc = Default::default();
    (cp, d, sub)
}

/// Finish recovery without clients, then open one session.
fn serve(e: &mut Engine<MemJournal>) {
    e.finish_reconnect(&[]).unwrap();
    e.step(
        Some(EngineInput::RecoveryControlsDrained),
        Some(RecordPermit {
            max_record_bytes: 16 << 20,
        }),
    )
    .unwrap();
    e.open_session(C1);
}

/// Every operation that names the parent of a subtree root. The parent is in
/// another shard, so none has an answer here; none may stop the engine.
#[test]
fn naming_the_parent_of_a_subtree_root_fails_without_a_panic() {
    let (cp, d, sub) = subtree();
    for (tid, op) in [
        Op::LookupParent { ino: d },
        Op::LookupName {
            ino: d,
            parent: None,
        },
        Op::LookupParent { ino: sub },
        Op::LookupName {
            ino: sub,
            parent: None,
        },
        Op::Getattr {
            path: FilePath::ino(d),
            mask: 0,
        },
    ]
    .into_iter()
    .enumerate()
    {
        let mut e = restore(1, cp.clone()).unwrap();
        serve(&mut e);
        let what = format!("{op:?}");
        let mut r = engine::Request::new(tid as u64 + 1, op);
        r.stamp = Timestamp::new(1_800_000_000, 0);
        let eff = e.handle_request(C1, r);
        let reply = common::replies(&eff);
        assert_eq!(reply.len(), 1, "{what}");
        assert_eq!(reply[0].result < 0, tid < 2, "{what}: {}", reply[0].result);
        assert!(!e.is_failed(), "{what}");
    }
}

#[test]
fn an_empty_shard_restores_and_shard_zero_still_needs_its_root() {
    let (mut cp, _, _) = subtree();
    cp.inodes.clear();
    assert!(restore(1, cp.clone()).is_ok());
    assert!(restore(0, cp).is_err());
}

#[test]
fn a_subtree_restores_and_round_trips() {
    let (cp, d, _) = subtree();
    assert!(restore(0, cp.clone()).is_err(), "shard 0 needs its root");
    let e = restore(1, cp.clone()).unwrap();
    assert_eq!(e.checkpoint().unwrap(), cp);
    assert!(e.inode(d).is_some());
}

#[test]
fn a_change_of_the_subtree_root_is_located_in_its_parent_shard() {
    let (cp, d, sub) = subtree();
    let seq = cp.covered_seq;
    let mut e = restore(1, cp).unwrap();
    serve(&mut e);
    e.open_session(C1);
    let mut tid = 0;
    for ino in [d, sub] {
        tid += 1;
        let mut r = engine::Request::new(
            tid,
            Op::Setattr {
                path: FilePath::ino(ino),
                args: SetattrArgs {
                    mask: engine::consts::CEPH_SETATTR_MODE,
                    mode: 0o700,
                    ..Default::default()
                },
            },
        );
        r.stamp = Timestamp::new(1_800_000_000, 0);
        e.handle_request(C1, r);
    }
    let at = |ino: Ino| {
        e.journal()
            .records()
            .iter()
            .filter(|(s, _)| *s > seq)
            .flat_map(|(_, r)| r.inodes.iter().zip(&r.inode_locations))
            .rfind(|(i, _)| i.ino == ino)
            .map(|(_, l)| l.clone())
    };
    assert_eq!(
        at(d),
        Some(InodeLocation::SubtreeRoot {
            dir: ROOT,
            name: b"d".to_vec()
        })
    );
    assert_eq!(
        at(sub),
        Some(InodeLocation::Primary {
            dir: d,
            name: b"sub".to_vec()
        })
    );
    let cp = e.checkpoint().unwrap();
    assert!(restore(1, cp).is_ok());
}

/// A complete shard 0 state, except that one directory names a parent this
/// state does not hold. Only a shard above 0 may have such a directory.
#[test]
fn shard_zero_refuses_a_directory_with_an_absent_parent() {
    let mut fs = Fs::new();
    let d = fs.mkdir(C1, ROOT, "d").unwrap();
    let mut cp = fs.e.checkpoint().unwrap();
    cp.sessions.clear();
    assert!(restore(0, cp.clone()).is_ok(), "the state is sound");
    let root = cp.inodes.iter_mut().find(|i| i.core.ino == ROOT).unwrap();
    root.entries.clear();
    root.core.dirstat.nsubdirs = 0;
    let dir = cp.inodes.iter_mut().find(|i| i.core.ino == d).unwrap();
    dir.parent = Some((d - 1, b"d".to_vec()));
    assert!(restore(0, cp).is_err());
}

#[test]
fn damaged_shard_states_are_refused() {
    let find =
        |cp: &EngineCheckpoint, ino| cp.inodes.iter().position(|i| i.core.ino == ino).unwrap();
    let (base, d, sub) = subtree();
    // The root belongs to shard 0 only.
    let mut fs = Fs::new();
    fs.mkdir(C1, ROOT, "x").unwrap();
    let mut cp = fs.e.checkpoint().unwrap();
    cp.sessions.clear();
    assert!(restore(1, cp).is_err(), "root in shard 1");
    // A local directory must name its child: sub's parent is in this shard.
    let mut cp = base.clone();
    let i = find(&cp, d);
    cp.inodes[i].entries.clear();
    cp.inodes[i].core.dirstat = Default::default();
    assert!(restore(1, cp).is_err(), "child without its local dentry");
    // Only a directory can be a subtree root.
    let mut cp = base.clone();
    cp.inodes.retain(|i| i.core.ino != d && i.core.ino != sub);
    assert_eq!(cp.inodes.len(), 1);
    assert!(restore(1, cp).is_err(), "file as a subtree root");
    // A linked directory needs a name somewhere.
    let mut cp = base.clone();
    let i = find(&cp, d);
    cp.inodes[i].parent = None;
    assert!(restore(1, cp).is_err(), "unnamed subtree root");
    // Two subtree roots cannot hold one name.
    let mut cp = base.clone();
    let mut twin = cp.inodes[find(&cp, d)].clone();
    twin.core.ino += 1000;
    twin.entries.clear();
    twin.core.dirstat = Default::default();
    cp.inodes.push(twin);
    assert!(restore(1, cp).is_err(), "two subtree roots under one name");
    // A number in use cannot also be free.
    let mut cp = base;
    cp.ino_alloc.free = vec![InoRange::new(d, 1)];
    cp.ino_alloc.floor = d + 1;
    assert!(restore(1, cp).is_err(), "live inode in the free list");
}
