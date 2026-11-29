//! Replay rules of the session and inode tables. The positive proof is a real
//! `ceph fs fail` (`current/ceph-ondisk-compat.md`).

use cephfs::journal::MetaBlob;
use cephfs::tables::{Intervals, PurgedEvent, SessionEvent, Tables};
use denc::EntityAddr;

const C: (u8, i64) = (8, 7);

fn set(r: &[(u64, u64)]) -> Intervals {
    let mut s = Intervals::default();
    for (a, b) in r {
        assert!(s.insert(*a, *b));
    }
    s
}

fn open(open: bool, cmapv: u64) -> SessionEvent {
    SessionEvent {
        inst: (
            C,
            EntityAddr::new(denc::AddrType::LEGACY, "127.0.0.1:1".parse().unwrap(), 1),
        ),
        open,
        cmapv,
        inos_to_free: Intervals::default(),
        inotablev: 0,
        metadata: Default::default(),
        inos_to_purge: Intervals::default(),
        auth_name: (8, b"admin".to_vec()),
    }
}

fn tables() -> Tables {
    let mut t = Tables {
        session_version: 4,
        sessions: Default::default(),
        ino_version: 9,
        free: set(&[(100, 900)]),
    };
    t.session(&open(true, 5)).unwrap();
    t
}

fn blob() -> MetaBlob {
    MetaBlob {
        lump_order: vec![],
        lumps: vec![],
        roots: vec![],
        table_tids: vec![],
        opened_ino: 0,
        allocated_ino: 0,
        used_preallocated_ino: 0,
        preallocated_inos: vec![],
        client: C,
        inotablev: 0,
        sessionmapv: 0,
        truncate_start: vec![],
        truncate_finish: vec![],
        destroyed_inodes: vec![],
        client_reqs: vec![],
        renamed_dirino: 0,
        renamed_dir_frags: vec![],
        client_flushes: vec![],
    }
}

/// A client gets a preallocation, with one inode allocated directly.
fn prealloc() -> MetaBlob {
    MetaBlob {
        allocated_ino: 100,
        preallocated_inos: vec![(200, 10)],
        inotablev: 11,
        sessionmapv: 6,
        client_reqs: vec![(C, 50, 0)],
        ..blob()
    }
}

#[test]
fn an_event_is_applied_once() {
    let mut t = tables();
    t.blob(&prealloc()).unwrap();
    assert_eq!((t.ino_version, t.session_version), (11, 6));
    assert_eq!(t.free, set(&[(101, 99), (210, 790)]));
    assert_eq!(t.sessions[&C].prealloc_inos, set(&[(200, 10)]));
    assert_eq!(t.sessions[&C].completed_requests, [(50, 100)].into());
    // The table object may already hold it.
    let after = t.clone();
    t.blob(&prealloc()).unwrap();
    t.session(&open(true, 5)).unwrap();
    t.session(&open(false, 5)).unwrap();
    assert_eq!(t, after);
    let used = MetaBlob {
        used_preallocated_ino: 203,
        sessionmapv: 7,
        client_reqs: vec![(C, 51, 51)],
        ..blob()
    };
    t.blob(&used).unwrap();
    assert_eq!(t.sessions[&C].prealloc_inos, set(&[(200, 3), (204, 6)]));
    // The client no longer needs tid 50.
    assert_eq!(t.sessions[&C].completed_requests, [(51, 203)].into());
    let flush = MetaBlob {
        client_flushes: vec![(C, 3, 0), (C, 5, 4), ((1, 7), 9, 0)],
        ..blob()
    };
    t.blob(&flush).unwrap();
    assert_eq!(t.sessions[&C].completed_flushes, [5].into());
}

#[test]
fn closing_frees_inodes_and_purging_frees_them_once() {
    let mut t = tables();
    t.blob(&prealloc()).unwrap();
    let mut close = open(false, 8);
    assert!(t.session(&close).is_err(), "an event is missing");
    close.cmapv = 7;
    close.inos_to_free = set(&[(200, 10)]);
    close.inotablev = 12;
    t.session(&close).unwrap();
    assert!(t.sessions.is_empty());
    assert_eq!(t.free, set(&[(101, 899)]));
    let purged = PurgedEvent {
        inos: set(&[(100, 1)]),
        inotablev: 13,
    };
    t.purged(&purged).unwrap();
    t.purged(&purged).unwrap();
    assert_eq!((t.free.clone(), t.ino_version), (set(&[(100, 900)]), 13));
}

#[test]
fn contradictions_are_damage() {
    let bad = |f: &dyn Fn(&mut MetaBlob)| {
        let mut m = prealloc();
        f(&mut m);
        tables().blob(&m)
    };
    assert!(bad(&|_| ()).is_ok(), "control");
    assert!(bad(&|m| m.allocated_ino = 5000).is_err(), "not free");
    assert!(bad(&|m| m.preallocated_inos = vec![(990, 20)]).is_err());
    assert!(bad(&|m| m.inotablev = 12).is_err(), "a lost table event");
    assert!(bad(&|m| m.sessionmapv = 8).is_err(), "a lost session event");
    let mut t = tables();
    t.blob(&prealloc()).unwrap();
    let used = MetaBlob {
        used_preallocated_ino: 300,
        sessionmapv: 7,
        ..blob()
    };
    assert!(t.blob(&used).is_err(), "never given to this client");
    let free_again = PurgedEvent {
        inos: set(&[(500, 1)]),
        inotablev: 12,
    };
    assert!(t.purged(&free_again).is_err(), "already free");
}
