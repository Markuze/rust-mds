//! Refusals of the loader. The positive proof is against a real C++ MDS
//! (`current/ceph-ondisk-compat.md`).

use cephfs::journal::{Event, decode_event, entries};
use cephfs::load::leaves;
use denc::{Bytes, BytesMut, Encode};

fn stream(parts: &[&[u8]], mut at: u64) -> BytesMut {
    let mut b = BytesMut::new();
    for p in parts {
        0x3141_5926_5358_9793u64.encode(&mut b, 0);
        (p.len() as u32).encode(&mut b, 0);
        b.extend_from_slice(p);
        at.encode(&mut b, 0);
        at += 20 + p.len() as u64;
    }
    b
}

#[test]
fn a_torn_last_entry_is_ignored_and_damage_is_not() {
    let whole = stream(&[b"one", b"second"], 1000);
    let (list, end) = entries(1, 1000, whole.clone().freeze()).unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(end, 1000 + whole.len() as u64);
    for cut in 24..whole.len() {
        let (list, end) = entries(1, 1000, whole.clone().freeze().slice(..cut)).unwrap();
        assert_eq!((list.len(), end), (1, 1023), "cut {cut}");
    }
    let mut bad = whole.clone();
    bad[23] ^= 1;
    assert!(entries(1, 1000, bad.freeze()).is_err(), "sentinel");
    // An entry from another position, such as an older journal.
    assert!(entries(1, 1004, whole.freeze()).is_err(), "start pointer");
}

#[test]
fn an_unknown_event_is_an_error_and_multi_rank_events_are_marked() {
    let event = |ty: u32| {
        let mut b = BytesMut::new();
        0u32.encode(&mut b, 0);
        denc::encode_versioned(&mut b, 1, 1, |b| ty.encode(b, 0));
        decode_event(b.freeze())
    };
    assert!(event(99).is_err());
    for ty in [3, 4, 5, 9, 11, 12, 21] {
        assert_eq!(event(ty).unwrap(), Event::Unsupported(ty));
    }
    assert!(decode_event(Bytes::new()).is_err());
}

#[test]
fn fragment_trees_give_their_leaves_and_damage_is_refused() {
    assert_eq!(leaves(&[]).unwrap(), [0]);
    // Split in two, then the upper half in four.
    let mut l = leaves(&[(0, 1), (0x0180_0000, 2)]).unwrap();
    l.sort();
    assert_eq!(
        l,
        [
            0x0100_0000,
            0x0380_0000,
            0x03a0_0000,
            0x03c0_0000,
            0x03e0_0000
        ]
    );
    assert!(leaves(&[(0, 25)]).is_err());
    assert!(leaves(&[(0, -1)]).is_err());
}

#[test]
fn interval_sets_split_and_join() {
    use cephfs::tables::Intervals;
    let mut s = Intervals::default();
    assert!(s.insert(10, 10));
    for (start, len) in [
        (10, 1),
        (19, 1),
        (5, 6),
        (19, 5),
        (0, 100),
        (3, 0),
        (u64::MAX, 2),
    ] {
        assert!(!s.insert(start, len), "{start}~{len}");
    }
    assert!(s.insert(20, 5) && s.insert(5, 5));
    assert_eq!(s.0, [(5, 20)].into());
    assert!(!s.erase(4, 2) && !s.erase(24, 2) && s.erase(12, 3));
    assert_eq!(s.0, [(5, 7), (15, 10)].into());
    assert!(!s.contains(12) && s.contains(11) && s.contains(15));
    assert!(s.insert(12, 3));
    assert_eq!(s.0, [(5, 20)].into());
    assert!(s.erase(5, 20) && s.0.is_empty());
}
