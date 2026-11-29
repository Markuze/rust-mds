//! UR-029 probe. Ceph keeps OSDMap, Incremental, `pg_pool_t` and CRUSH names as
//! `std::string`: opaque bytes, never UTF-8 checked (`pool_snap_info_t::decode`,
//! `OSDMap::decode`, `decode_32_or_64_string_map` in `CrushWrapper.cc`). The monitor stores a
//! pool snapshot name as given (`POOL_OP_CREATE_SNAP`: `pp.add_snap(m->name.c_str(), ...)`)
//! and rejects only an empty pool name (`prepare_new_pool`). A name with bytes that are not
//! UTF-8 must therefore not make the whole map undecodable.
//!
//! Method: take a recorded privmon map, overwrite one length-prefixed name with bytes of the
//! same length (no frame length changes), recompute the map crc exactly as
//! `OSDMap::encode` / `OSDMap::Incremental::encode` do, then decode. A same-length UTF-8
//! control patch of the same bytes must decode: that proves the patch and the crc fix are
//! sound, so the only difference left is UTF-8 validity.
//!
//! All tests assert the CORRECT (C++-compatible) behaviour.

mod common;

use std::sync::Arc;

use bytes::Bytes;
use common::*;
use denc::{EntityAddrVec, RawMessage};
use osdc::objecter::{ConnSink, ObjecterConfig, ObjecterEvent, OsdConnection, OsdTransport};
use osdc::{Incremental, MOsdMap, Objecter, OsdMap, PgId, ceph_crc32c};
use tokio::sync::mpsc;

const BAD: [u8; 2] = [0xff, 0xfe];

fn privmon(name: &str) -> Vec<u8> {
    read(&testdata().join(format!("privmon/{name}"))).to_vec()
}

fn le32(d: &[u8], o: usize) -> usize {
    u32::from_le_bytes(d[o..o + 4].try_into().unwrap()) as usize
}

/// Recompute the crc of a v8 OSDMap or Incremental wrapper: crc32c(-1) over the bytes before
/// the crc field, continued over the bytes after it up to the end of the wrapper (for an
/// Incremental the tail is `full_crc`).
fn fix_crc(d: &mut [u8]) {
    assert_eq!(d[0], 8, "v8 wrapper");
    let end = 6 + le32(d, 2);
    let client = 6;
    let osd = client + 6 + le32(d, client + 2);
    let off = osd + 6 + le32(d, osd + 2);
    let mut crc = ceph_crc32c(u32::MAX, &d[..off]);
    if off + 4 < end {
        crc = ceph_crc32c(crc, &d[off + 4..end]);
    }
    d[off..off + 4].copy_from_slice(&crc.to_le_bytes());
}

/// Replace the single length-prefixed string `old` with `new` (same length), fix the crc.
fn patch_name(src: &[u8], old: &[u8], new: &[u8]) -> Bytes {
    assert_eq!(old.len(), new.len(), "same length keeps every frame length");
    let mut pat = (old.len() as u32).to_le_bytes().to_vec();
    pat.extend_from_slice(old);
    let hits: Vec<usize> = src
        .windows(pat.len())
        .enumerate()
        .filter(|(_, w)| *w == &pat[..])
        .map(|(i, _)| i)
        .collect();
    assert_eq!(hits.len(), 1, "{old:?} must occur once, found at {hits:?}");
    let mut d = src.to_vec();
    d[hits[0] + 4..hits[0] + 4 + new.len()].copy_from_slice(new);
    fix_crc(&mut d);
    Bytes::from(d)
}

/// Every pg of every pool maps to the same up and acting sets.
fn assert_same_placement(want: &OsdMap, got: &OsdMap, what: &str) {
    assert_eq!(want.epoch, got.epoch, "{what}: epoch");
    let mut n = 0;
    for (&id, pool) in &want.pools {
        for seed in 0..pool.pg_num {
            let pg = PgId::new(id as u64, seed);
            assert_eq!(
                want.pg_to_up_acting_osds(pg),
                got.pg_to_up_acting_osds(pg),
                "{what}: placement of {id}.{seed:x}"
            );
            n += 1;
        }
    }
    assert!(n > 50, "{what}: {n} pgs compared");
}

/// The patched full map must decode and place every pg as the unpatched map does.
fn check_full(file: &str, old: &[u8], good: &[u8], bad: &[u8], site: &str) {
    let src = privmon(file);
    let orig = OsdMap::decode(&Bytes::from(src.clone())).unwrap();
    let ctl = OsdMap::decode(&patch_name(&src, old, good))
        .unwrap_or_else(|e| panic!("control: {file} with UTF-8 {good:02x?} must decode: {e}"));
    assert_same_placement(&orig, &ctl, "control");
    let old_s = String::from_utf8_lossy(old);
    let got = OsdMap::decode(&patch_name(&src, old, bad)).unwrap_or_else(|e| {
        panic!(
            "UR-029 DEFECT: full OSDMap {file} with {site} {old_s:?} -> bytes {bad:02x?} \
             must decode (Ceph keeps std::string bytes); OsdMap::decode returned Err: {e}"
        )
    });
    assert_same_placement(&orig, &got, site);
}

/// Passes at HEAD: the same-length patch and the crc fix are sound for every site probed.
#[test]
fn controls_same_length_utf8_patches_decode() {
    for (file, old, good) in [
        ("full.30", &b"s1"[..], &b"zz"[..]),
        ("full.30", b"snappy", b"snapzz"),
        ("full.60", b"ssdrule", b"ssdruzz"),
        ("full.60", b"ssd", b"szz"),
        ("full.60", b"s2", b"zz"),
    ] {
        let orig = OsdMap::decode(&Bytes::from(privmon(file))).unwrap();
        let m = OsdMap::decode(&patch_name(&privmon(file), old, good)).unwrap();
        assert_same_placement(&orig, &m, file);
    }
    for (file, old, good) in [
        ("inc.27", &b"snappy"[..], &b"snapzz"[..]),
        ("inc.30", b"s1", b"zz"),
        ("inc.31", b"s2", b"zz"),
        ("inc.32", b"s2", b"zz"),
        ("inc.60", b"ssdrule", b"ssdruzz"),
    ] {
        Incremental::decode(&patch_name(&privmon(file), old, good)).unwrap();
    }
}

#[test]
fn full_map_with_non_utf8_pool_snapshot_name_decodes() {
    // pool `snappy` snapshot `s1` (pool.rs:84, PoolSnapInfo.name)
    check_full("full.30", b"s1", b"zz", &BAD, "pool snapshot name");
}

#[test]
fn full_map_with_latin1_pool_snapshot_name_decodes() {
    // `rados mksnap` from a Latin-1 shell: e9 = 'é' in ISO-8859-1, not valid UTF-8 here
    check_full("full.30", b"s1", b"zz", &[0xe9, 0x31], "pool snapshot name");
}

#[test]
fn full_map_with_non_utf8_pool_name_decodes() {
    // OSDMap pool_name map (osdmap.rs:530)
    check_full(
        "full.30",
        b"snappy",
        b"snapzz",
        b"snap\xff\xfe",
        "pool name",
    );
}

#[test]
fn full_map_with_non_utf8_crush_rule_name_decodes() {
    // CRUSH rule_name_map (crush/mod.rs:404, decode_32_or_64_string_map)
    check_full(
        "full.60",
        b"ssdrule",
        b"ssdruzz",
        b"ssdru\xff\xfe",
        "CRUSH rule name",
    );
}

#[test]
fn full_map_with_non_utf8_crush_class_name_decodes() {
    // CRUSH class_name map (crush/mod.rs:591, denc String)
    check_full("full.60", b"ssd", b"szz", b"s\xff\xfe", "CRUSH device class name");
}

/// The incremental that adds the snapshot (new_pools carries the whole pg_pool_t) must decode
/// and apply; the result must place every pg as the recorded full map does.
#[test]
fn incremental_with_non_utf8_pool_snapshot_name_decodes_and_applies() {
    let base = OsdMap::decode(&Bytes::from(privmon("full.29"))).unwrap();
    let want = OsdMap::decode(&Bytes::from(privmon("full.30"))).unwrap();
    let src = privmon("inc.30");
    let ctl = Incremental::decode(&patch_name(&src, b"s1", b"zz"))
        .unwrap_or_else(|e| panic!("control: inc.30 with UTF-8 snap name must decode: {e}"));
    let mut m = base.clone();
    m.apply_incremental(&ctl).unwrap();
    assert_same_placement(&want, &m, "control");

    let inc = Incremental::decode(&patch_name(&src, b"s1", &BAD)).unwrap_or_else(|e| {
        panic!(
            "UR-029 DEFECT: Incremental inc.30 whose new_pools snapshot name is bytes \
             {BAD:02x?} must decode; Incremental::decode returned Err: {e}"
        )
    });
    let mut m = base;
    m.apply_incremental(&inc).unwrap();
    assert_same_placement(&want, &m, "pool snapshot name");
}

#[test]
fn incremental_with_non_utf8_new_pool_name_decodes() {
    // new_pool_names (osdmap.rs:1533): the incremental that creates pool `snappy`
    let src = privmon("inc.27");
    Incremental::decode(&patch_name(&src, b"snappy", b"snapzz")).expect("control");
    let r = Incremental::decode(&patch_name(&src, b"snappy", b"snap\xff\xfe"));
    if let Err(e) = r {
        panic!(
            "UR-029 DEFECT: Incremental inc.27 whose new pool name is bytes \
             b\"snap\\xff\\xfe\" must decode; Incremental::decode returned Err: {e}"
        );
    }
}

/// An incremental CRUSH change decodes (the blob stays raw) but `apply_incremental` decodes
/// the CRUSH blob (osdmap.rs:1387-1389): it must apply too.
#[test]
fn incremental_with_non_utf8_crush_rule_name_applies() {
    let base = OsdMap::decode(&Bytes::from(privmon("full.59"))).unwrap();
    let want = OsdMap::decode(&Bytes::from(privmon("full.60"))).unwrap();
    let src = privmon("inc.60");
    let ctl = Incremental::decode(&patch_name(&src, b"ssdrule", b"ssdruzz")).unwrap();
    let mut m = base.clone();
    m.apply_incremental(&ctl).expect("control applies");
    assert_same_placement(&want, &m, "control");

    let inc = Incremental::decode(&patch_name(&src, b"ssdrule", b"ssdru\xff\xfe"))
        .expect("the CRUSH blob is kept raw by Incremental::decode");
    let mut m = base;
    if let Err(e) = m.apply_incremental(&inc) {
        panic!(
            "UR-029 DEFECT: inc.60 whose CRUSH rule name is b\"ssdru\\xff\\xfe\" must apply; \
             OsdMap::apply_incremental returned Err: {e}"
        );
    }
    assert_same_placement(&want, &m, "CRUSH rule name");
}

// ---- Objecter consequence: the map stops advancing ----

struct NullConn;
impl OsdConnection for NullConn {
    fn send(&self, _msg: RawMessage) -> bool {
        true
    }
    fn features(&self) -> u64 {
        0
    }
    fn mark_down(&self) {}
}

struct NullTransport;
impl OsdTransport for NullTransport {
    fn connect(&self, _osd: i32, _a: &EntityAddrVec, _s: ConnSink) -> Arc<dyn OsdConnection> {
        Arc::new(NullConn)
    }
}

fn drain(ev: &mut mpsc::UnboundedReceiver<ObjecterEvent>) -> Vec<ObjecterEvent> {
    let mut v = Vec::new();
    while let Ok(e) = ev.try_recv() {
        v.push(e);
    }
    v
}

fn blocklisted(evs: &[ObjecterEvent]) -> usize {
    evs.iter()
        .map(|e| match e {
            ObjecterEvent::Blocklisted { addrs } => addrs.len(),
            _ => 0,
        })
        .sum()
}

/// History in which pool snapshot `s2` (created at epoch 31, removed only with its pool at
/// epoch 73) has the name `snap`; inc.31 and inc.32 re-encode the pool with it.
fn history_incs(snap: &[u8]) -> MOsdMap {
    let fsid = OsdMap::decode(&Bytes::from(privmon("full.30"))).unwrap().fsid;
    let mut m = MOsdMap {
        fsid,
        newest_map: 60,
        ..Default::default()
    };
    for e in 31..=60u32 {
        let raw = privmon(&format!("inc.{e}"));
        let raw = if e == 31 || e == 32 {
            patch_name(&raw, b"s2", snap)
        } else {
            Bytes::from(raw)
        };
        m.incremental_maps.insert(e, raw);
    }
    m
}

/// Running rank: map at epoch 30, then the monitor sends epochs 31..=60 (privmon 45..60 add
/// blocklist entries). Returns (epoch after delivery, epoch after redelivery, events).
async fn run_rank(snap: &[u8]) -> (u32, u32, Vec<ObjecterEvent>) {
    let (o, mut ev) = Objecter::start(Arc::new(NullTransport), ObjecterConfig::default());
    let full30 = Bytes::from(privmon("full.30"));
    let first = history_incs(snap);
    let mut m = MOsdMap {
        fsid: first.fsid,
        newest_map: 30,
        ..Default::default()
    };
    m.maps.insert(30, full30);
    o.handle_osd_map(m);
    let _ = o.status().await; // the actor handles commands in order: map 30 is in
    assert_eq!(o.epoch(), 30, "first map");
    o.handle_osd_map(first.clone());
    let _ = o.status().await;
    let after = o.epoch();
    // the rank re-subscribes; the monitor resends the same immutable incrementals
    o.handle_osd_map(first);
    let _ = o.status().await;
    let again = o.epoch();
    let evs = drain(&mut ev);
    o.shutdown();
    (after, again, evs)
}

/// Passes at HEAD: with a UTF-8 name the same flows reach epoch 60 and see the blocklist.
#[tokio::test]
async fn objecter_controls_utf8_snapshot_name_advance() {
    let (after, again, evs) = run_rank(b"zz").await;
    assert_eq!((after, again), (60, 60), "{evs:?}");
    assert!(blocklisted(&evs) >= 3, "{evs:?}");
    let (e, evs) = first_map(b"zz").await;
    assert_eq!(e, 60, "{evs:?}");
}

#[tokio::test]
async fn objecter_running_rank_map_advances_past_non_utf8_snapshot_name() {
    let (after, again, evs) = run_rank(b"zz").await;
    assert_eq!((after, again), (60, 60), "control: {evs:?}");
    assert!(blocklisted(&evs) >= 3, "control: blocklist events {evs:?}");

    let (after, again, evs) = run_rank(&BAD).await;
    let reqs: Vec<_> = evs
        .iter()
        .filter(|e| matches!(e, ObjecterEvent::RequestMap { .. }))
        .collect();
    println!(
        "UR-029 observed: epoch after delivery {after}, after redelivery {again}, \
         blocklisted addrs {}, MapApplied {:?}, RequestMap {reqs:?}",
        blocklisted(&evs),
        evs.iter()
            .filter(|e| matches!(e, ObjecterEvent::MapApplied { .. }))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        (after, again),
        (60, 60),
        "UR-029 DEFECT: with snapshot name bytes {BAD:02x?} in inc.31 the Objecter map \
         must advance to epoch 60 (C++ does); it stays frozen. Events: {evs:?}"
    );
    assert!(
        blocklisted(&evs) >= 3,
        "UR-029 DEFECT: blocklist entries of epochs 45..60 never applied: {evs:?}"
    );
}

/// Restarted or standby rank: the monitor's first answer is the latest full map, and it
/// carries the snapshot.
async fn first_map(snap: &[u8]) -> (u32, Vec<ObjecterEvent>) {
    let (o, mut ev) = Objecter::start(Arc::new(NullTransport), ObjecterConfig::default());
    let raw = patch_name(&privmon("full.60"), b"s2", snap);
    let fsid = OsdMap::decode(&Bytes::from(privmon("full.60"))).unwrap().fsid;
    let mut m = MOsdMap {
        fsid,
        newest_map: 60,
        ..Default::default()
    };
    m.maps.insert(60, raw);
    o.handle_osd_map(m);
    let _ = o.status().await;
    let e = o.epoch();
    let evs = drain(&mut ev);
    o.shutdown();
    (e, evs)
}

#[tokio::test]
async fn objecter_restarted_rank_gets_first_map_with_non_utf8_snapshot_name() {
    let (e, evs) = first_map(b"zz").await;
    assert_eq!(e, 60, "control: {evs:?}");

    let (e, evs) = first_map(&BAD).await;
    println!("UR-029 observed: restarted rank epoch {e}, events {evs:?}");
    assert_eq!(
        e, 60,
        "UR-029 DEFECT: a restarted rank whose latest full map has snapshot name bytes \
         {BAD:02x?} must install epoch 60; it has no OSDMap (epoch {e}). Events: {evs:?}"
    );
}
