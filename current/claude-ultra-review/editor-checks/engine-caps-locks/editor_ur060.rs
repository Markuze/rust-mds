//! Area-editor check for UR-060: an oversized Xx flush must move the inode
//! xattr_version past the client's version (Locker::decode_new_xattrs).
mod common;

use common::*;
use engine::consts::*;
use engine::*;

fn flush(fs: &Fs, client: ClientId, ino: Ino, tid: u64, dirty: u32) -> CapUpdate {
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
        dirty,
        flush_tid: tid,
        oldest_flush_tid: tid,
        ..Default::default()
    }
}

#[test]
fn ur060_oversized_xattr_flush_moves_the_version_past_the_client() {
    let mut fs = Fs::new();
    let f = fs.create(C1, ROOT, "f", CEPH_O_RDWR).unwrap();
    assert_ne!(fs.issued(f, C1) & XX, 0);
    let before = fs.stat(f);
    let v = before.xattr_version;
    let mut big = XattrMap::new();
    big.insert(b"user.big".to_vec(), vec![0; 70_000]);
    let mut m = flush(&fs, C1, f, 1, XX);
    m.xattrs = Some((v + 1, big));
    fs.cap_update(C1, m);
    let after = fs.stat(f);
    assert_eq!(after.xattrs, before.xattrs, "the oversized blob is dropped");
    let st = fs.getattr(C2, f, XS).unwrap();
    eprintln!(
        "flushed v+1={} stored={} getattr reply xattr_version={}",
        v + 1,
        after.xattr_version,
        st.xattr_version
    );
    assert_eq!(after.xattr_version, v + 2, "C++ stores client version + 1");
}
