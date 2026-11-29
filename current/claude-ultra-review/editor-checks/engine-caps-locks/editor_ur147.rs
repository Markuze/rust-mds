//! Area-editor check for UR-147: a stale cap that still owes write bits must
//! not be force-revoked when a later eval removes only read bits
//! (Locker::revoke_stale_cap tests cap->revoking() & CEPH_CAP_ANY_WR).
mod common;

use common::*;
use engine::consts::*;
use engine::*;

fn evicts(eff: &[Effect], c: ClientId) -> usize {
    eff.iter()
        .filter(|e| matches!(e, Effect::EvictClient { client } if *client == c))
        .count()
}

fn mode_change(fs: &mut Fs, c: ClientId, f: Ino) -> (u64, Vec<Effect>) {
    fs.send(
        c,
        Op::Setattr {
            path: FilePath::ino(f),
            args: SetattrArgs {
                mask: CEPH_SETATTR_MODE,
                mode: 0o600,
                ..Default::default()
            },
        },
    )
}

fn open(fs: &mut Fs, c: ClientId, f: Ino, flags: u32) -> (u64, Vec<Effect>) {
    fs.send(
        c,
        Op::Open {
            path: FilePath::ino(f),
            flags,
            mode: 0,
            mask: 0,
            old_size: 0,
        },
    )
}

/// Corrected reproduction: C1 keeps no write bit in `pending`, so the later
/// loss is read-only while Fx|Fw|Fb are still being revoked.
#[test]
fn ur147_corrected_stale_cap_keeps_outstanding_write_revocation() {
    let mut fs = Fs::new();
    let f = fs.create(C1, ROOT, "f", CEPH_O_RDWR).unwrap();
    fs.want(C1, f, P | FS | FR | FC);
    let (_t2, eff) = open(&mut fs, C2, f, CEPH_O_RDONLY);
    let rv: Vec<_> = revokes(&eff).into_iter().filter(|m| m.client == C1).collect();
    let c1 = fs.e.cap(f, C1).unwrap().clone();
    eprintln!(
        "after C2 RDONLY open: C1 revokes={} pending={:#x} issued={:#x} revoking={:#x}",
        rv.len(),
        c1.pending(),
        c1.issued(),
        c1.revoking()
    );
    assert_ne!(c1.revoking() & (FX | FW | FB), 0, "setup: write bits under revocation");
    assert_eq!(c1.pending() & CEPH_CAP_ANY_WR, 0, "setup: no write bit left in pending");
    let eff = fs.e.session_stale(C1);
    assert_eq!(evicts(&eff, C1), 1);
    let (_t3, eff) = mode_change(&mut fs, C3, f);
    let c1 = fs.e.cap(f, C1).unwrap().clone();
    eprintln!(
        "after C3 SETATTR mode: pending={:#x} issued={:#x} second-evicts={}",
        c1.pending(),
        c1.issued(),
        evicts(&eff, C1)
    );
    let (t4, eff) = open(&mut fs, C2, f, CEPH_O_RDWR);
    let c2_write = reply_for(&eff, C2, t4)
        .and_then(|r| r.target.as_ref())
        .map_or(0, |t| t.cap.caps & (FW | FB))
        | caps_to(&eff, C2)
            .iter()
            .fold(0, |a, m| a | (m.caps & (FW | FB)));
    eprintln!("C2 RDWR open: write bits granted to C2 = {c2_write:#x}");
    assert_eq!(
        c1.issued() & (FX | FW | FB),
        FX | FW | FB,
        "the stale writer still owes Fx|Fw|Fb until it is fenced"
    );
    assert_eq!(c2_write, 0, "no second writer before the stale writer is closed");
}

/// The member proposal's steps: C2 opens O_RDWR, so C1 keeps Fw in pending
/// and every later loss contains Fw. HEAD already evicts here.
#[test]
fn ur147_member_proposal_steps_do_not_reach_the_defect() {
    let mut fs = Fs::new();
    let f = fs.create(C1, ROOT, "f", CEPH_O_RDWR).unwrap();
    let (_t2, _eff) = open(&mut fs, C2, f, CEPH_O_RDWR);
    let c1 = fs.e.cap(f, C1).unwrap().clone();
    eprintln!(
        "after C2 RDWR open: pending={:#x} issued={:#x} revoking={:#x}",
        c1.pending(),
        c1.issued(),
        c1.revoking()
    );
    let eff = fs.e.session_stale(C1);
    assert_eq!(evicts(&eff, C1), 1);
    let (_t3, _eff) = mode_change(&mut fs, C3, f);
    let c1 = fs.e.cap(f, C1).unwrap().clone();
    eprintln!(
        "after C3 SETATTR mode: pending={:#x} issued={:#x} revoking={:#x}",
        c1.pending(),
        c1.issued(),
        c1.revoking()
    );
    assert_ne!(c1.issued() & (FX | FB), 0, "HEAD keeps the write bits on this path");
}

/// Trace what C2 and C3 get at HEAD after the forced revocation.
#[test]
fn ur147_trace_second_writer() {
    let mut fs = Fs::new();
    let f = fs.create(C1, ROOT, "f", CEPH_O_RDWR).unwrap();
    fs.want(C1, f, P | FS | FR | FC);
    let (t2, eff2) = open(&mut fs, C2, f, CEPH_O_RDONLY);
    eprintln!("t2 reply now: {}", reply_for(&eff2, C2, t2).is_some());
    fs.e.session_stale(C1);
    let (t3, eff3) = mode_change(&mut fs, C3, f);
    eprintln!(
        "after SETATTR: t2 reply={} t3 reply={} C2 caps msgs={:?}",
        reply_for(&eff3, C2, t2).map(|r| r.result).is_some(),
        reply_for(&eff3, C3, t3).map(|r| r.result).is_some(),
        caps_to(&eff3, C2).iter().map(|m| (m.op_name(), m.caps)).collect::<Vec<_>>()
    );
    let eff = fs.settle(&eff3);
    eprintln!(
        "settled: t3 reply={} C2 caps msgs={:?}",
        reply_for(&eff, C3, t3).map(|r| r.result).is_some(),
        caps_to(&eff, C2).iter().map(|m| (m.op_name(), m.caps)).collect::<Vec<_>>()
    );
    // A new writer that nobody else blocks.
    let (t5, eff5) = open(&mut fs, C3, f, CEPH_O_RDWR);
    let eff5b = fs.settle(&eff5);
    let mut all = eff5.clone();
    all.extend(eff5b);
    let r = reply_for(&all, C3, t5);
    eprintln!(
        "C3 RDWR open: reply={:?} caps msgs to C3={:?} C1 issued={:#x} C1 cap present={}",
        r.map(|r| (r.result, r.target.as_ref().map(|t| t.cap.caps))),
        caps_to(&all, C3).iter().map(|m| (m.op_name(), m.caps)).collect::<Vec<_>>(),
        fs.e.cap(f, C1).map_or(0, |c| c.issued()),
        fs.e.cap(f, C1).is_some()
    );
}
