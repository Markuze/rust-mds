//! UR-002 probe. Client sizes reach unchecked `calc_new_max_size` and rstat
//! arithmetic. Each test asserts the correct behaviour, so each fails at
//! HEAD 57c30b3 and its message shows the defect.
mod common;
use common::*;
use engine::consts::*;
use engine::*;
use std::panic::{AssertUnwindSafe, catch_unwind};

/// 2^63-1: the kernel `MAX_LFS_FILESIZE` and the largest `loff_t`.
const I64_MAX: u64 = i64::MAX as u64;

fn size_args(size: u64) -> SetattrArgs {
    SetattrArgs {
        mask: CEPH_SETATTR_SIZE,
        size,
        ..Default::default()
    }
}

fn text(p: Box<dyn std::any::Any + Send>) -> String {
    p.downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| p.downcast_ref::<String>().cloned())
        .unwrap_or_default()
}

/// MKNOD /f, SETATTR size 2^63-1 while no writer holds a range, then OPEN
/// O_WRONLY. Returns `None` when the engine refuses the size (also correct).
fn zero_range_fs() -> Option<(Fs, EngineCheckpoint, Ino)> {
    let mut fs = Fs::new();
    let seed = fs.e.checkpoint().unwrap();
    let f = fs.mkfile(C1, ROOT, "f").unwrap();
    if let Err(e) = fs.setattr(C1, f, size_args(I64_MAX)) {
        println!("UR-002 SETATTR size 2^63-1 refused with {e:?}");
        return None;
    }
    assert!(
        fs.stat(f).client_ranges.is_empty(),
        "precondition: no writer holds a range, got {:?}",
        fs.stat(f).client_ranges
    );
    let st = fs.open(C1, f, CEPH_O_WRONLY).unwrap();
    println!(
        "UR-002 OPEN O_WRONLY acknowledged: size={} max_size={} client_ranges={:?} \
         committed_seq={}",
        st.size,
        st.max_size,
        fs.stat(f).client_ranges,
        fs.e.journal().committed_seq()
    );
    Some((fs, seed, f))
}

#[test]
fn ur002_zero_writer_range_checkpoint_restores() {
    let Some((fs, _, _)) = zero_range_fs() else {
        return;
    };
    let cp = fs.e.checkpoint().expect("the engine is drained");
    let r = Engine::restore(config(), MemJournal::at_seq(cp.covered_seq, false), cp);
    assert!(
        r.is_ok(),
        "checked restore of the live checkpoint failed: {:?}",
        r.err()
    );
}

#[test]
fn ur002_zero_writer_range_wal_replays() {
    let Some((fs, seed, _)) = zero_range_fs() else {
        return;
    };
    let mut replay = Engine::restore(
        config(),
        MemJournal::at_seq(seed.covered_seq, false),
        seed.clone(),
    )
    .unwrap();
    for (seq, record) in
        fs.e.journal()
            .records()
            .iter()
            .filter(|(s, _)| *s > seed.covered_seq)
    {
        let r = replay.replay_record(*seq, record);
        assert!(
            r.is_ok(),
            "replay of committed record {seq} ({:?}) failed: {:?}",
            record.kind,
            r.err()
        );
        *replay.journal_mut() = MemJournal::at_seq(*seq, false);
    }
}

#[test]
fn ur002_setattr_u64_max_does_not_panic() {
    let mut fs = Fs::new();
    let f = fs.mkfile(C1, ROOT, "f").unwrap();
    let r = catch_unwind(AssertUnwindSafe(|| fs.setattr(C1, f, size_args(u64::MAX))));
    match r {
        Ok(res) => println!("UR-002 SETATTR size u64::MAX returned {res:?}"),
        Err(p) => panic!("SETATTR size u64::MAX panicked the engine: {}", text(p)),
    }
}

#[test]
fn ur002_setattr_i64_max_beside_other_bytes_does_not_panic() {
    let mut fs = Fs::new();
    let g = fs.mkfile(C1, ROOT, "g").unwrap();
    fs.setattr(C1, g, size_args(1)).unwrap();
    let f = fs.mkfile(C1, ROOT, "f").unwrap();
    println!("UR-002 root rbytes before: {}", fs.stat(ROOT).rstat.rbytes);
    let r = catch_unwind(AssertUnwindSafe(|| fs.setattr(C1, f, size_args(I64_MAX))));
    match r {
        Ok(res) => println!("UR-002 SETATTR size 2^63-1 returned {res:?}"),
        Err(p) => panic!("SETATTR size 2^63-1 beside 1 byte panicked: {}", text(p)),
    }
}

#[test]
fn ur002_step_cap_update_u64_max_size_does_not_panic() {
    let mut fs = Fs::new();
    // Every mount holds a root cap. No file and no write permission needed.
    fs.getattr(C1, ROOT, CEPH_STAT_CAP_INODE).unwrap();
    let cap = fs.e.cap(ROOT, C1).expect("root cap").clone();
    let update = CapUpdate {
        op: CEPH_CAP_OP_UPDATE,
        ino: ROOT,
        cap_id: cap.cap_id,
        seq: cap.last_sent,
        issue_seq: cap.last_issue,
        mseq: cap.mseq,
        caps: cap.issued(),
        wanted: cap.wanted() | CEPH_CAP_FILE_WR,
        max_size: u64::MAX,
        ..Default::default()
    };
    let key = SessionKey {
        client: C1,
        incarnation: fs.e.session(C1).unwrap().epoch,
    };
    let input = EngineInput::CapUpdate { key, update };
    let permit = Some(RecordPermit {
        max_record_bytes: 1 << 20,
    });
    let r = catch_unwind(AssertUnwindSafe(|| fs.e.step(Some(input), permit)));
    match r {
        Ok(s) => println!("UR-002 Engine::step returned {:?}", s.map(|s| s.state)),
        Err(p) => panic!("Engine::step panicked on one MClientCaps: {}", text(p)),
    }
}

#[test]
fn ur002_setattr_2pow63_keeps_rstat_sane_and_unlink_does_not_panic() {
    let mut fs = Fs::new();
    let f = fs.mkfile(C1, ROOT, "f").unwrap();
    let set = fs.setattr(C1, f, size_args(1 << 63));
    let root = fs.stat(ROOT).rstat.rbytes;
    println!(
        "UR-002 SETATTR size 2^63: {:?}; committed_seq={}; root rbytes={root}",
        set.as_ref().map(|s| s.size),
        fs.e.journal().committed_seq()
    );
    let cp = fs.e.checkpoint().expect("the engine is drained");
    let restored = Engine::restore(config(), MemJournal::at_seq(cp.covered_seq, false), cp)
        .map(|e| e.inode(ROOT).unwrap().rstat.rbytes);
    println!("UR-002 checkpoint restore of that image: root rbytes {restored:?}");
    let unlink = catch_unwind(AssertUnwindSafe(|| fs.unlink(C2, ROOT, "f"))).map_err(text);
    println!(
        "UR-002 later UNLINK /f by C2: {:?}",
        unlink.as_ref().map(|r| r.as_ref().map(|x| x.result))
    );
    assert!(
        set.is_err() || root >= 0,
        "acknowledged SETATTR left root rbytes negative: {root}"
    );
    assert!(unlink.is_ok(), "later UNLINK panicked: {:?}", unlink.err());
}

/// The tree already holds data, so SETATTR 2^63-1 alone panics in
/// `Rstat::add` (dev profile). A prior SETATTR 2^63 on a second file moves
/// root rbytes down by 2^63 first, so no step panics and the zero range
/// still commits in the dev profile.
#[test]
fn ur002_zero_writer_range_on_populated_tree_checkpoint_restores() {
    let mut fs = Fs::new();
    let g = fs.mkfile(C1, ROOT, "g").unwrap();
    fs.setattr(C1, g, size_args(4096)).unwrap();
    let h = fs.mkfile(C1, ROOT, "h").unwrap();
    let f = fs.mkfile(C1, ROOT, "f").unwrap();
    for (ino, size) in [(h, 1u64 << 63), (f, I64_MAX)] {
        if let Err(e) = fs.setattr(C1, ino, size_args(size)) {
            println!("UR-002 SETATTR size {size} refused with {e:?}");
            return;
        }
        println!(
            "UR-002 SETATTR {ino:#x} size {size}: root rbytes {}",
            fs.stat(ROOT).rstat.rbytes
        );
    }
    let st = fs.open(C1, f, CEPH_O_WRONLY).unwrap();
    println!(
        "UR-002 OPEN O_WRONLY acknowledged: max_size={} client_ranges={:?}",
        st.max_size,
        fs.stat(f).client_ranges
    );
    let cp = fs.e.checkpoint().expect("the engine is drained");
    let r = Engine::restore(config(), MemJournal::at_seq(cp.covered_seq, false), cp);
    assert!(
        r.is_ok(),
        "checked restore of the live checkpoint failed: {:?}",
        r.err()
    );
}
