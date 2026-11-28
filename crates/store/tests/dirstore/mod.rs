//! Shared workload for the directory-object store tests.
#![allow(dead_code)]

use engine::consts::*;
use engine::journal::MemJournal;
use engine::types::*;
use engine::{CapUpdate, Effect, Engine, EngineConfig, Op, Request};

pub const C1: ClientId = 4100;
pub const C2: ClientId = 4200;
pub const MAX: usize = 1 << 20;

pub struct Client {
    pub tid: u64,
}

impl Client {
    pub fn req(&mut self, e: &mut Engine<MemJournal>, client: ClientId, op: Op) {
        self.tid += 1;
        let mut r = Request::new(self.tid, op);
        r.stamp = Timestamp::new((1_700_000_000u64 + self.tid) as u32, 7);
        // Every earlier call has returned, as a real client reports.
        r.oldest_client_tid = self.tid;
        let eff = e.handle_request(client, r);
        drain(e, eff);
    }
}

pub fn mkdir(dir: Ino, name: &str) -> Op {
    Op::Mkdir {
        path: FilePath::child(dir, name),
        mode: 0o755,
        xattrs: XattrMap::new(),
        ino: 0,
    }
}

pub fn create(dir: Ino, name: &str) -> Op {
    Op::Create {
        path: FilePath::child(dir, name),
        flags: CEPH_O_CREAT | CEPH_O_RDWR,
        mode: 0o644,
        layout: Default::default(),
        xattrs: XattrMap::new(),
        ino: 0,
    }
}

/// Acknowledge revokes like a client so parked requests run.
pub fn drain(e: &mut Engine<MemJournal>, eff: Vec<Effect>) {
    let mut todo: Vec<engine::CapMessage> = eff
        .iter()
        .filter_map(|x| match x {
            Effect::Caps(m) if m.op == CEPH_CAP_OP_REVOKE => Some(m.clone()),
            _ => None,
        })
        .collect();
    while let Some(m) = todo.pop() {
        let ack = CapUpdate {
            op: CEPH_CAP_OP_UPDATE,
            ino: m.ino,
            cap_id: m.cap_id,
            seq: m.seq,
            issue_seq: m.issue_seq,
            mseq: m.mseq,
            caps: m.caps,
            wanted: m.wanted,
            ..Default::default()
        };
        let more = e.handle_cap_update(m.client, ack);
        todo.extend(more.iter().filter_map(|x| match x {
            Effect::Caps(c) if c.op == CEPH_CAP_OP_REVOKE => Some(c.clone()),
            _ => None,
        }));
    }
}

pub fn engine() -> Engine<MemJournal> {
    let mut e = Engine::new(EngineConfig::default(), MemJournal::new());
    e.open_session(C1);
    e
}

/// Namespace, hard links, renames, strays, jobs, a cap flush and a
/// journaled session close.
pub fn workload(e: &mut Engine<MemJournal>) {
    let mut c = Client { tid: 0 };
    c.req(e, C1, mkdir(CEPH_INO_ROOT, "d1"));
    let d1 = e.lookup_name(CEPH_INO_ROOT, b"d1").unwrap();
    c.req(e, C1, mkdir(CEPH_INO_ROOT, "d2"));
    let d2 = e.lookup_name(CEPH_INO_ROOT, b"d2").unwrap();
    c.req(e, C1, mkdir(d1, "deep"));
    let deep = e.lookup_name(d1, b"deep").unwrap();
    for i in 0..6 {
        c.req(e, C1, create(deep, &format!("f{i}")));
    }
    c.req(e, C1, create(d1, "f"));
    let f = e.lookup_name(d1, b"f").unwrap();
    c.req(
        e,
        C1,
        Op::Link {
            path: FilePath::child(d2, "hard"),
            target: FilePath::child(d1, "f"),
        },
    );
    c.req(
        e,
        C1,
        Op::Setattr {
            path: FilePath::ino(f),
            args: engine::SetattrArgs {
                mask: CEPH_SETATTR_SIZE | CEPH_SETATTR_MTIME,
                size: 1 << 20,
                ..Default::default()
            },
        },
    );
    // Shrink: a truncate job.
    c.req(
        e,
        C1,
        Op::Setattr {
            path: FilePath::ino(f),
            args: engine::SetattrArgs {
                mask: CEPH_SETATTR_SIZE,
                size: 10,
                ..Default::default()
            },
        },
    );
    // A cap flush with dirty attributes.
    if let Some(cap) = e.cap(f, C1).cloned()
        && cap.issued() & CEPH_CAP_FILE_WR != 0
    {
        let eff = e.handle_cap_update(
            C1,
            CapUpdate {
                op: CEPH_CAP_OP_UPDATE,
                ino: f,
                cap_id: cap.cap_id,
                seq: cap.last_sent,
                issue_seq: cap.last_issue,
                mseq: cap.mseq,
                caps: cap.issued(),
                wanted: cap.wanted(),
                dirty: CEPH_CAP_FILE_WR,
                flush_tid: 1,
                oldest_flush_tid: 1,
                size: 20,
                ..Default::default()
            },
        );
        drain(e, eff);
    }
    c.req(
        e,
        C1,
        Op::Rename {
            dst: FilePath::child(d1, "g"),
            src: FilePath::child(d1, "f"),
        },
    );
    // A directory moves with its subtree.
    c.req(
        e,
        C1,
        Op::Rename {
            dst: FilePath::child(d2, "moved"),
            src: FilePath::child(d1, "deep"),
        },
    );
    c.req(
        e,
        C1,
        Op::Setxattr {
            path: FilePath::ino(d1),
            name: b"user.dir".to_vec(),
            value: b"v".to_vec(),
            flags: 0,
        },
    );
    // Primary unlinked while a remote link remains.
    c.req(
        e,
        C1,
        Op::Unlink {
            path: FilePath::child(d1, "g"),
        },
    );
    c.req(
        e,
        C1,
        Op::Unlink {
            path: FilePath::child(d2, "hard"),
        },
    );
    for i in 0..6 {
        c.req(
            e,
            C1,
            Op::Unlink {
                path: FilePath::child(deep, &format!("f{i}")),
            },
        );
    }
    c.req(
        e,
        C1,
        Op::Rmdir {
            path: FilePath::child(d2, "moved"),
        },
    );
    // C1 drops its caps on everything it unlinked, so purges can run.
    let held: Vec<Ino> = e
        .inode_numbers()
        .into_iter()
        .filter(|ino| e.inode(*ino).is_some_and(|i| i.nlink == 0))
        .collect();
    for ino in held {
        if let Some(cap) = e.cap(ino, C1).cloned() {
            let eff = e.handle_cap_release(
                C1,
                &[engine::CapReleaseItem {
                    ino,
                    cap_id: cap.cap_id,
                    mseq: cap.mseq,
                    issue_seq: cap.last_issue,
                }],
            );
            drain(e, eff);
        }
    }
    // One more call retires the earlier completed requests, so their
    // targets may be purged.
    c.req(e, C1, mkdir(CEPH_INO_ROOT, "d3"));
    finish_jobs(e);
    // A second client works and closes its session.
    e.open_session(C2);
    c.req(e, C2, create(d1, "c2"));
    let eff = e.close_session(C2, false);
    drain(e, eff);
}

/// Report every pending purge and truncate as done, as the daemon would.
pub fn finish_jobs(e: &mut Engine<MemJournal>) {
    for _ in 0..8 {
        let jobs = e.pending_jobs();
        if jobs.is_empty() {
            return;
        }
        for job in jobs {
            let input = engine::EngineInput::LifecycleCompleted {
                id: job.id,
                result: engine::LifecycleResult::Done,
            };
            let permit = engine::RecordPermit {
                max_record_bytes: MAX,
            };
            if let Ok(step) = e.step(Some(input), Some(permit)) {
                drain(e, step.effects);
            }
            quiet(e);
        }
    }
}

pub fn quiet(e: &mut Engine<MemJournal>) {
    e.journal_mut().commit_all();
    let eff = e.journal_committed();
    drain(e, eff);
}
