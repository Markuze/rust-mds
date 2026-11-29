//! Probe for canonical issue UR-024 (claude-ultra-review).
//!
//! Each `ur024_*` defect test asserts the C++ MDS behaviour, so it fails at
//! HEAD 57c30b3 if the defect exists:
//! - `MDCache::broadcast_quota_to_client(cur, exclude_ct, true)` from
//!   `Server::handle_client_setvxattr` (Server.cc:6498-6499) sends
//!   MClientQuota to every cap holder other than the requester, whatever the
//!   usage (`MDCache.cc:2148-2149`, `goto update`).
//! - `MDCache::predirty_journal_parents` calls
//!   `broadcast_quota_to_client(pin)` for every ancestor whose rstat it
//!   changes (MDCache.cc:2465; deferred scatter path CInode.cc:2848).
//!
//! The control test must pass at HEAD. It shows that the harness sees
//! quota pushes, and that C1 is a valid cap holder of /q.

mod common;

use common::*;
use engine::consts::*;
use engine::*;

const GIB10: i64 = 10 << 30;
const MIB1: i64 = 1 << 20;

/// Every `Effect::Quota` for `ino` in `eff`, as (client, rstat, quota).
fn quota_pushes(eff: &[Effect], ino: Ino) -> Vec<(ClientId, Rstat, Quota)> {
    eff.iter()
        .filter_map(|e| match e {
            Effect::Quota {
                client,
                ino: i,
                rstat,
                quota,
            } if *i == ino => Some((*client, *rstat, *quota)),
            _ => None,
        })
        .collect()
}

fn rsize(r: &Rstat) -> i64 {
    r.rfiles + r.rsubdirs
}

/// A FILE_WR size flush (same shape as the flush helper in test_g0_caps.rs).
fn size_flush(fs: &Fs, client: ClientId, ino: Ino, tid: u64, size: u64) -> CapUpdate {
    let cap = fs.e.cap(ino, client).unwrap().clone();
    CapUpdate {
        op: CEPH_CAP_OP_FLUSH,
        ino,
        cap_id: cap.cap_id,
        seq: cap.last_sent,
        issue_seq: cap.last_issue,
        mseq: cap.mseq,
        caps: cap.issued(),
        wanted: cap.wanted(),
        dirty: FW,
        flush_tid: tid,
        oldest_flush_tid: tid,
        size,
        mtime: ts(9000 + tid as u32),
        ctime: ts(9000 + tid as u32),
        ..Default::default()
    }
}

/// Control (expected to PASS at HEAD): a create directly in /q touches /q,
/// so push_quota(/q) runs and C1 gets the push at the file limit.
#[test]
fn ur024_control_a_create_directly_in_the_quota_root_pushes() {
    let mut fs = Fs::new();
    let q = fs.mkdir(C1, ROOT, "q").unwrap();
    fs.setxattr(C2, q, "ceph.quota.max_files", b"2", 0).unwrap();
    fs.mkfile(C2, q, "f").unwrap();
    let pushes = quota_pushes(&fs.last, q);
    println!("control: quota pushes for /q after create /q/f: {pushes:?}");
    assert!(
        pushes
            .iter()
            .any(|(c, r, quota)| *c == C1 && rsize(r) == 2 && quota.max_files == 2),
        "control: expected a push for /q to C1 at rsize 2; got {pushes:?}"
    );
}

/// Case 1 (hint): A = C1 holds caps on /q. B = C2 sets
/// ceph.quota.max_bytes on /q. After the commit, A must get MClientQuota.
#[test]
fn ur024_1_a_limit_set_reaches_another_cap_holder() {
    let mut fs = Fs::new();
    let q = fs.mkdir(C1, ROOT, "q").unwrap();
    assert!(fs.e.cap(q, C1).is_some(), "precondition: C1 holds a cap on /q");
    fs.setxattr(C2, q, "ceph.quota.max_bytes", b"10737418240", 0)
        .unwrap();
    assert_eq!(
        fs.e.inode(q).unwrap().quota.max_bytes,
        GIB10,
        "precondition: the limit is committed"
    );
    assert!(fs.e.cap(q, C1).is_some(), "precondition: C1 still holds a cap");
    let pushes = quota_pushes(&fs.last, q);
    println!("case 1: quota pushes for /q after C2 set max_bytes=10GiB: {pushes:?}");
    assert!(
        pushes
            .iter()
            .any(|(c, _, quota)| *c == C1 && quota.max_bytes == GIB10),
        "UR-024 case 1: C2 set ceph.quota.max_bytes=10GiB on /q. C1 holds a cap \
         on /q but got no MClientQuota (C++ broadcast_quota_to_client with \
         exclude_ct=C2, quota_change=true pushes to C1). Pushes for /q: {pushes:?}"
    );
}

/// Case 2: a limit raise with unchanged usage must reach a holder that got
/// the old limit by a push. Otherwise its kernel keeps the old max_files.
#[test]
fn ur024_2_a_limit_raise_with_unchanged_usage_reaches_a_pushed_holder() {
    let mut fs = Fs::new();
    let q = fs.mkdir(C1, ROOT, "q").unwrap();
    fs.setxattr(C2, q, "ceph.quota.max_files", b"1", 0).unwrap();
    // /q itself counts as one subdir: rsize 1 >= max_files 1, so C1 is pushed.
    let first = quota_pushes(&fs.last, q);
    assert!(
        first
            .iter()
            .any(|(c, r, quota)| *c == C1 && rsize(r) == 1 && quota.max_files == 1),
        "precondition: C1 got max_files=1 at rsize 1; got {first:?}"
    );
    fs.setxattr(C2, q, "ceph.quota.max_files", b"1000", 0)
        .unwrap();
    assert_eq!(fs.e.inode(q).unwrap().quota.max_files, 1000);
    assert!(fs.e.cap(q, C1).is_some(), "precondition: C1 still holds a cap");
    let pushes = quota_pushes(&fs.last, q);
    println!("case 2: quota pushes for /q after C2 raised max_files 1 -> 1000: {pushes:?}");
    assert!(
        pushes
            .iter()
            .any(|(c, _, quota)| *c == C1 && quota.max_files == 1000),
        "UR-024 case 2: C2 raised max_files 1 -> 1000 on /q with unchanged usage. \
         C1 last got max_files=1 and gets no new MClientQuota, so its client keeps \
         max_files=1 (kernel quota.c: rvalue 1 + delta 1 > max 1 gives EDQUOT). \
         Pushes for /q: {pushes:?}"
    );
}

/// Case 3: a quota clear must reach a holder that learned the limit from an
/// InodeStat (it has no earlier push).
#[test]
fn ur024_3_a_quota_clear_reaches_a_holder_that_learned_it_from_a_reply() {
    let mut fs = Fs::new();
    let q = fs.mkdir(C1, ROOT, "q").unwrap();
    fs.setxattr(C2, q, "ceph.quota.max_bytes", b"10737418240", 0)
        .unwrap();
    let set = quota_pushes(&fs.last, q);
    println!("case 3: quota pushes for /q after C2 set max_bytes=10GiB: {set:?}");
    let st = fs.getattr(C1, q, 0).unwrap();
    let settle = fs.last.clone();
    fs.settle(&settle);
    assert_eq!(
        st.quota.max_bytes, GIB10,
        "precondition: C1 learned max_bytes=10GiB from the getattr InodeStat"
    );
    fs.rmxattr(C2, q, "ceph.quota.max_bytes").unwrap();
    assert!(!fs.e.inode(q).unwrap().quota.is_enabled());
    assert!(fs.e.cap(q, C1).is_some(), "precondition: C1 still holds a cap");
    let pushes = quota_pushes(&fs.last, q);
    println!("case 3: quota pushes for /q after C2 removed max_bytes: {pushes:?}");
    assert!(
        pushes
            .iter()
            .any(|(c, _, quota)| *c == C1 && !quota.is_enabled()),
        "UR-024 case 3: C2 removed ceph.quota.max_bytes on /q. C1 holds a cap and \
         knows max_bytes=10GiB from an InodeStat, but gets no MClientQuota with \
         the cleared quota. Pushes for /q: {pushes:?}"
    );
}

/// Case 4 (hint): B = C2 creates files in /q/sub. The quota root /q is an
/// ancestor, not the parent. A = C1 holds caps on /q and must get a push
/// when /q's rsize reaches max_files.
#[test]
fn ur024_4_a_create_in_a_subdirectory_pushes_for_the_ancestor_quota_root() {
    let mut fs = Fs::new();
    let q = fs.mkdir(C1, ROOT, "q").unwrap();
    let sub = fs.mkdir(C1, q, "sub").unwrap();
    // rsize(/q) = 2 (/q and /q/sub). The limit allows two more entries.
    fs.setxattr(C2, q, "ceph.quota.max_files", b"4", 0).unwrap();
    let initial = quota_pushes(&fs.last, q);
    println!("case 4: initial quota pushes for /q: {initial:?}");
    let mut all = Vec::new();
    for name in ["f1", "f2"] {
        fs.mkfile(C2, sub, name).unwrap();
        all.extend(fs.last.clone());
    }
    let core = fs.e.inode(q).unwrap();
    assert_eq!(
        (core.rstat.rfiles, core.rstat.rsubdirs),
        (2, 2),
        "precondition: /q's rstat counts both files (rsize 4 = max_files 4)"
    );
    assert!(fs.e.cap(q, C1).is_some(), "precondition: C1 still holds a cap");
    let pushes = quota_pushes(&all, q);
    let sub_pushes = quota_pushes(&all, sub);
    println!("case 4: quota pushes for /q during creates in /q/sub: {pushes:?}");
    println!("case 4: quota pushes for /q/sub during creates in /q/sub: {sub_pushes:?}");
    assert!(
        pushes
            .iter()
            .any(|(c, r, _)| *c == C1 && rsize(r) == 4),
        "UR-024 case 4: C2 created /q/sub/f1 and /q/sub/f2. /q has max_files=4 and \
         rsize 4 now, but C1 (a cap holder on /q) got no MClientQuota for /q \
         (C++ predirty_journal_parents calls broadcast_quota_to_client for each \
         ancestor). Pushes for /q: {pushes:?}"
    );
}

/// Case 5 (verifier correction): a size flush of a file directly in /q
/// grows /q's rbytes past 7/8 of max_bytes. C1 holds caps on /q and must
/// get a push. A cap flush touches only the file.
#[test]
fn ur024_5_a_size_flush_in_the_quota_root_pushes_for_the_quota_root() {
    let mut fs = Fs::new();
    let q = fs.mkdir(C1, ROOT, "q").unwrap();
    fs.setxattr(C2, q, "ceph.quota.max_bytes", b"1048576", 0)
        .unwrap();
    let f = fs.create(C2, q, "f", CEPH_O_RDWR).unwrap();
    assert_ne!(fs.issued(f, C2) & FW, 0, "precondition: C2 holds Fw on /q/f");
    let eff = fs.cap_update(C2, size_flush(&fs, C2, f, 1, MIB1 as u64));
    assert_eq!(fs.e.inode(f).unwrap().size, MIB1 as u64, "precondition: size flushed");
    assert_eq!(
        fs.e.inode(q).unwrap().rstat.rbytes,
        MIB1,
        "precondition: /q's rbytes = 1 MiB = max_bytes"
    );
    assert!(fs.e.cap(q, C1).is_some(), "precondition: C1 still holds a cap");
    let pushes = quota_pushes(&eff, q);
    println!("case 5: quota pushes for /q after a 1 MiB size flush of /q/f: {pushes:?}");
    assert!(
        pushes
            .iter()
            .any(|(c, r, _)| *c == C1 && r.rbytes == MIB1),
        "UR-024 case 5: a FILE_WR flush grew /q/f to 1 MiB, so rbytes(/q) = \
         max_bytes(/q) = 1 MiB. C1 holds a cap on /q but got no MClientQuota \
         (C++ Locker::_do_cap_update -> predirty_journal_parents -> \
         broadcast_quota_to_client). Pushes for /q: {pushes:?}"
    );
}
