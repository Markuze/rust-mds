//! Directory-object store stage 2: the WAL record carries the primary
//! location of each inode image as a schema-3 tail field
//! (`design/dirstore.md` section 3).

use bytes::{BufMut, Bytes, BytesMut};

use engine::inode::InodeCore;
use engine::journal::{InodeLocation, JournalRecord, RecordKind};
use store::record;

fn image(ino: u64) -> InodeCore {
    InodeCore::new(ino, 0o100644, 0, 0, engine::types::Timestamp::new(1, 0))
}

fn located() -> JournalRecord {
    let mut rec = JournalRecord::new(RecordKind::Rename);
    rec.inodes = vec![image(1), image(0x1000), image(0x1001), image(0x2000)];
    rec.inode_locations = vec![
        InodeLocation::Root,
        InodeLocation::Primary {
            dir: 1,
            name: b"dir".to_vec(),
        },
        InodeLocation::Stray,
        InodeLocation::SubtreeRoot {
            dir: 1,
            name: b"sub".to_vec(),
        },
    ];
    rec
}

/// Rebuild a frame around `body` with the record's own version.
fn reframe(body: &[u8]) -> Bytes {
    let mut out = BytesMut::new();
    let s = denc::encode_start(&mut out, record::RECORD_VERSION, record::RECORD_VERSION);
    out.put_slice(body);
    denc::encode_finish(&mut out, s);
    out.freeze()
}

#[test]
fn locations_round_trip() {
    let rec = located();
    let back = record::decode_record(&record::encode_record(&rec)).unwrap();
    assert_eq!(back, rec);
}

#[test]
fn records_without_the_tail_decode_with_no_locations() {
    // A record written before the tail existed ends after its base fields.
    // Strip the stamp block (2 bytes) and the empty location vector (4).
    let mut rec = JournalRecord::new(RecordKind::Create);
    rec.inodes = vec![image(0x1000)];
    let body = record::encode_record(&rec);
    let old = reframe(&body[6..body.len() - 6]);
    let back = record::decode_record(&old).unwrap();
    assert!(back.inode_locations.is_empty());
    assert_eq!(back.metadata_txn_id, None);
    assert_eq!(back.inodes, rec.inodes);
}

#[test]
fn records_with_only_the_stamp_decode_with_no_locations() {
    // The interim writer emitted the stamp block alone.
    let mut rec = JournalRecord::new(RecordKind::Create);
    rec.metadata_txn_id = Some(7);
    let body = record::encode_record(&rec);
    let interim = reframe(&body[6..body.len() - 4]);
    let back = record::decode_record(&interim).unwrap();
    assert_eq!(back.metadata_txn_id, Some(7));
    assert!(back.inode_locations.is_empty());
}

#[test]
fn a_newer_field_after_the_locations_is_skipped() {
    let rec = located();
    let body = record::encode_record(&rec);
    let mut extended = body[6..].to_vec();
    extended.extend_from_slice(&0xdead_beef_u32.to_le_bytes());
    let back = record::decode_record(&reframe(&extended)).unwrap();
    assert_eq!(back, rec);
}

#[test]
fn a_location_count_that_differs_from_the_images_is_corrupt() {
    let mut rec = located();
    rec.inode_locations.pop();
    let bytes = record::encode_record(&rec);
    assert!(record::decode_record(&bytes).is_err());
}

#[test]
fn an_unknown_location_kind_is_corrupt() {
    let mut rec = JournalRecord::new(RecordKind::Create);
    rec.inodes = vec![image(0x1000)];
    rec.inode_locations = vec![InodeLocation::Stray];
    let body = record::encode_record(&rec);
    let mut bad = body[6..].to_vec();
    // The location is the last frame: header 6 bytes, then the kind byte.
    let kind_at = bad.len() - 1;
    assert_eq!(bad[kind_at], 2);
    bad[kind_at] = 9;
    assert!(record::decode_record(&reframe(&bad)).is_err());
}
