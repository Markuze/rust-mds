//! UR-020 measurement (scratch only, not a repository test): count the
//! production steps and time of a session close and of one CAP_RELEASE
//! message, for a client that holds read caps on N files.
mod common;

use common::*;
use engine::consts::*;
use engine::*;
use std::time::{Duration, Instant};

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

/// C2 creates n files; C1 stats each one and gets a read cap (no range).
fn build(n: usize) -> (Fs, Vec<Ino>) {
    let mut fs = Fs::new();
    fs.check = false;
    let mut inos = Vec::with_capacity(n);
    for k in 0..n {
        inos.push(fs.mkfile(C2, ROOT, &format!("f{k}")).unwrap());
    }
    for f in &inos {
        fs.getattr(C1, *f, CEPH_STAT_CAP_INODE_ALL).unwrap();
    }
    fs.retire_completed(C2);
    fs.e.journal_mut().set_auto_commit(false);
    (fs, inos)
}

/// Drive like the daemon pump. Returns (steps, records, elapsed, busy_probe).
fn drive(fs: &mut Fs, input: EngineInput, probe_at: usize) -> (usize, u64, Duration, Option<bool>) {
    let first = fs.e.journal().last_seq();
    let mut input = Some(input);
    let mut steps = 0;
    let mut busy = None;
    let t0 = Instant::now();
    loop {
        steps += 1;
        let s = fs.e.step(input.take(), permit()).expect("step");
        let mut state = s.state;
        if let StepState::WaitingCommit(_) = state {
            let before = fs.e.journal().last_seq();
            fs.e.journal_mut().commit_all();
            state = fs.e.journal_event(JournalEvent::Committed(before)).state;
        }
        if steps == probe_at && state == StepState::NeedsAdmission {
            // Another client's GETATTR offered in the middle of the drain.
            let k3 = key(&fs.e, C3);
            let mut req = Request::new(
                900_000,
                Op::Getattr {
                    path: FilePath::ino(ROOT),
                    mask: CEPH_STAT_CAP_INODE,
                },
            );
            req.oldest_client_tid = 900_000;
            let r = fs.e.step(
                Some(EngineInput::Request {
                    key: k3,
                    request: req,
                }),
                permit(),
            );
            busy = Some(matches!(r, Err(StepError::Busy { .. })));
        }
        if state != StepState::NeedsAdmission {
            break;
        }
    }
    (steps, fs.e.journal().last_seq() - first, t0.elapsed(), busy)
}

#[test]
fn ur020_close_and_release_step_counts() {
    for n in [1_000usize, 4_000, 16_000] {
        // Session close.
        let (mut fs, _) = build(n);
        let caps = fs.e.session(C1).unwrap().caps.len();
        let k = key(&fs.e, C1);
        let (steps, records, dt, busy) =
            drive(&mut fs, EngineInput::CloseSession { key: k, kill: false }, 10);
        eprintln!(
            "UR-020 close: files={n} C1 caps={caps} steps={steps} records={records} \
             elapsed={dt:?} per_step={:?} other GETATTR during drain Busy={busy:?}",
            dt / steps as u32
        );
        // One CAP_RELEASE message with 170 items (CEPH_CAPS_PER_RELEASE).
        let (mut fs, inos) = build(n);
        let items: Vec<CapReleaseItem> = inos
            .iter()
            .take(170)
            .map(|ino| {
                let cap = fs.e.cap(*ino, C1).unwrap().clone();
                CapReleaseItem {
                    ino: *ino,
                    cap_id: cap.cap_id,
                    mseq: cap.mseq,
                    issue_seq: cap.last_issue,
                }
            })
            .collect();
        let k = key(&fs.e, C1);
        let (steps, records, dt, busy) =
            drive(&mut fs, EngineInput::CapRelease { key: k, items }, 10);
        eprintln!(
            "UR-020 release: files={n} items=170 steps={steps} records={records} \
             elapsed={dt:?} per_step={:?} other GETATTR during drain Busy={busy:?}",
            dt / steps as u32
        );
    }
}
