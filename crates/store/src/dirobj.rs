//! Directory-object codecs for `design/dirstore.md` section 2.
//!
//! These bytes are the Rust on-disk values. They are not a C++ dirfrag. A
//! newer writer may append fields inside a version frame; this decoder skips
//! that tail. Bytes after the frame are corrupt. `max_bytes` rejects an
//! encoded value before a caller stores it.

use bytes::{Buf, BufMut, Bytes, BytesMut};
use denc::{DecodeError, decode_start, encode_finish, encode_start, need};
use engine::durability::{LifecycleIntent, RecoverySemantics, SessionKey};
use engine::ino::InoAllocState;
use engine::inode::InodeCore;
use engine::journal::CompletedRequest;

use crate::record::{
    get_completed_request, get_ino_alloc, get_inode, get_lifecycle, put_completed_request,
    put_ino_alloc, put_inode, put_lifecycle,
};
use crate::stable::StoreError;

/// Longest dentry or link name stored in one value.
pub const MAX_NAME: usize = 4096;
/// Remote links stored on one primary dentry.
pub const MAX_REMOTE_LINKS: usize = 4096;
/// Completed requests stored for one session.
pub const MAX_COMPLETED: usize = 65536;
/// Xattr on every directory-object that records the last applied WAL sequence.
pub const SEQ_XATTR: &str = "seq";

const VERSION: u8 = 1;

/// One directory omap value. A primary dentry carries the inode image.
#[derive(Debug, Clone, PartialEq)]
pub struct DirEntry {
    pub ino: u64,
    pub primary: bool,
    pub inode: Option<InodeCore>,
    pub remote_links: Vec<(u64, Vec<u8>)>,
}

/// Retry history of one session. The omap key is [`encode_session_key`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionState {
    pub completed: Vec<CompletedRequest>,
    pub flushes: Vec<u64>,
    pub oldest_client_tid: u64,
    pub oldest_flush_tid: u64,
}

/// Primary `(dir, name)` stored by `rmds.anchor` and `rmds.openfiles`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrimaryLink {
    pub dir: u64,
    pub name: Vec<u8>,
}

/// Root inode of one shard, with the sequence folded into it.
#[derive(Debug, Clone, PartialEq)]
pub struct RootImage {
    pub inode: InodeCore,
    pub seq: u64,
}

/// A subtree root of shard `s >= 1`: the authoritative image, and the
/// primary dentry in the parent shard that names it.
#[derive(Debug, Clone, PartialEq)]
pub struct SubtreeRootImage {
    pub inode: InodeCore,
    pub link: PrimaryLink,
    pub seq: u64,
}

pub fn dir_object(ino: u64) -> String {
    format!("rmds.dir.{ino:x}")
}
pub fn root_object(shard: u64) -> String {
    format!("rmds.root.{shard}")
}
pub fn stray_object(shard: u64) -> String {
    format!("rmds.stray.{shard}")
}
pub fn anchor_object(shard: u64) -> String {
    format!("rmds.anchor.{shard}")
}
/// Session retry history. `rmds.sessions.<rank>` is the separate durable
/// session table of `crate::sessions`, so this object has its own name.
pub fn retry_object(shard: u64) -> String {
    format!("rmds.retry.{shard}")
}
/// Cleanup receipts of closed sessions: session key -> closing sequence.
pub fn cleanup_object(shard: u64) -> String {
    format!("rmds.cleanup.{shard}")
}
/// Small scalar tables of one shard: allocator, job and cap id floors.
pub fn meta_object(shard: u64) -> String {
    format!("rmds.meta.{shard}")
}
pub fn jobs_object(shard: u64) -> String {
    format!("rmds.jobs.{shard}")
}
pub fn openfiles_object(shard: u64) -> String {
    format!("rmds.openfiles.{shard}")
}

/// Omap key ordered by `(hash24, name)`. `hash` is the low 24 bits.
pub fn encode_dentry_key(hash: u32, name: &[u8]) -> Result<Vec<u8>, StoreError> {
    if hash > 0x00ff_ffff || name.len() > MAX_NAME {
        return Err(StoreError::Capacity);
    }
    let mut key = Vec::with_capacity(4 + name.len());
    key.extend_from_slice(&hash.to_be_bytes());
    key.extend_from_slice(name);
    Ok(key)
}

pub fn decode_dentry_key(key: &[u8]) -> Result<(u32, Vec<u8>), DecodeError> {
    if key.len() < 4 {
        return Err(invalid("DentryKey", "short key"));
    }
    let hash = u32::from_be_bytes(key[..4].try_into().unwrap());
    if hash > 0x00ff_ffff || key.len() - 4 > MAX_NAME {
        return Err(invalid("DentryKey", "key out of bounds"));
    }
    Ok((hash, key[4..].to_vec()))
}

pub fn encode_session_key(key: &SessionKey) -> [u8; 16] {
    let mut out = [0; 16];
    out[..8].copy_from_slice(&key.client.to_le_bytes());
    out[8..].copy_from_slice(&key.incarnation.to_le_bytes());
    out
}

pub fn decode_session_key(key: &[u8]) -> Result<SessionKey, DecodeError> {
    if key.len() != 16 {
        return Err(invalid("SessionKey", "key length"));
    }
    Ok(SessionKey {
        client: u64::from_le_bytes(key[..8].try_into().unwrap()),
        incarnation: u64::from_le_bytes(key[8..].try_into().unwrap()),
    })
}

pub fn encode_id_key(id: u64) -> [u8; 8] {
    id.to_be_bytes()
}

pub fn decode_id_key(key: &[u8]) -> Result<u64, DecodeError> {
    if key.len() != 8 {
        return Err(invalid("IdKey", "key length"));
    }
    Ok(u64::from_be_bytes(key.try_into().unwrap()))
}

pub fn encode_seq(seq: u64) -> Bytes {
    Bytes::copy_from_slice(&seq.to_le_bytes())
}

/// The first eight bytes are the sequence. A longer value is a newer tail.
pub fn decode_seq(bytes: &[u8]) -> Result<u64, DecodeError> {
    if bytes.len() < 8 {
        return Err(invalid("seq", "short xattr"));
    }
    Ok(u64::from_le_bytes(bytes[..8].try_into().unwrap()))
}

pub fn encode_dir_entry(entry: &DirEntry, max_bytes: usize) -> Result<Bytes, StoreError> {
    check_dir_entry(entry)?;
    let mut buf = BytesMut::new();
    let start = encode_start(&mut buf, VERSION, VERSION);
    buf.put_u64_le(entry.ino);
    buf.put_u8(u8::from(entry.primary));
    if entry.primary {
        put_inode(&mut buf, entry.inode.as_ref().unwrap());
        put_links(&mut buf, &entry.remote_links);
    }
    encode_finish(&mut buf, start);
    bounded(max_bytes, buf)
}

pub fn decode_dir_entry(bytes: &Bytes) -> Result<DirEntry, DecodeError> {
    let mut input = bytes.clone();
    let frame = decode_start(&mut input, VERSION, "DirEntry")?;
    if frame.v < VERSION || !input.is_empty() {
        return Err(invalid("DirEntry", "bad frame"));
    }
    let mut body = frame.body;
    let ino = get_u64(&mut body)?;
    let primary = match get_u8(&mut body)? {
        0 => false,
        1 => true,
        _ => return Err(invalid("DirEntry", "primary flag")),
    };
    let (inode, remote_links) = if primary {
        let inode = get_inode(&mut body)?;
        if inode.ino != ino {
            return Err(invalid("DirEntry", "inode number"));
        }
        (Some(inode), get_links(&mut body)?)
    } else {
        (None, Vec::new())
    };
    Ok(DirEntry {
        ino,
        primary,
        inode,
        remote_links,
    })
}

pub fn encode_session(state: &SessionState, max_bytes: usize) -> Result<Bytes, StoreError> {
    if state.completed.len() > MAX_COMPLETED || state.flushes.len() > MAX_COMPLETED {
        return Err(StoreError::Capacity);
    }
    let mut buf = BytesMut::new();
    let start = encode_start(&mut buf, VERSION, VERSION);
    buf.put_u32_le(state.completed.len() as u32);
    for done in &state.completed {
        put_completed_request(&mut buf, done, RecoverySemantics::RetainedTargets3);
    }
    buf.put_u32_le(state.flushes.len() as u32);
    for tid in &state.flushes {
        buf.put_u64_le(*tid);
    }
    buf.put_u64_le(state.oldest_client_tid);
    buf.put_u64_le(state.oldest_flush_tid);
    encode_finish(&mut buf, start);
    bounded(max_bytes, buf)
}

pub fn decode_session(bytes: &Bytes) -> Result<SessionState, DecodeError> {
    let mut input = bytes.clone();
    let frame = decode_start(&mut input, VERSION, "SessionState")?;
    if frame.v < VERSION || !input.is_empty() {
        return Err(invalid("SessionState", "bad frame"));
    }
    let mut body = frame.body;
    let n = get_u32(&mut body)? as usize;
    if n > MAX_COMPLETED {
        return Err(invalid("SessionState", "too many completions"));
    }
    let mut completed = Vec::with_capacity(n);
    for _ in 0..n {
        completed.push(get_completed_request(
            &mut body,
            RecoverySemantics::RetainedTargets3,
        )?);
    }
    let nflush = get_u32(&mut body)? as usize;
    if nflush > MAX_COMPLETED {
        return Err(invalid("SessionState", "too many flushes"));
    }
    let mut flushes = Vec::with_capacity(nflush);
    for _ in 0..nflush {
        flushes.push(get_u64(&mut body)?);
    }
    Ok(SessionState {
        completed,
        flushes,
        oldest_client_tid: get_u64(&mut body)?,
        oldest_flush_tid: get_u64(&mut body)?,
    })
}

pub fn encode_job(job: &LifecycleIntent, max_bytes: usize) -> Result<Bytes, StoreError> {
    let mut buf = BytesMut::new();
    put_lifecycle(&mut buf, job);
    bounded(max_bytes, buf)
}

pub fn decode_job(bytes: &Bytes) -> Result<LifecycleIntent, DecodeError> {
    let mut input = bytes.clone();
    let job = get_lifecycle(&mut input)?;
    if !input.is_empty() {
        return Err(invalid("LifecycleIntent", "trailing bytes"));
    }
    Ok(job)
}

pub fn encode_alloc(state: &InoAllocState, max_bytes: usize) -> Result<Bytes, StoreError> {
    let mut buf = BytesMut::new();
    put_ino_alloc(&mut buf, state);
    bounded(max_bytes, buf)
}

pub fn decode_alloc(bytes: &Bytes) -> Result<InoAllocState, DecodeError> {
    let mut input = bytes.clone();
    let state = get_ino_alloc(&mut input)?;
    if !input.is_empty() {
        return Err(invalid("InoAllocState", "trailing bytes"));
    }
    Ok(state)
}

pub fn encode_link(link: &PrimaryLink, max_bytes: usize) -> Result<Bytes, StoreError> {
    check_name(&link.name)?;
    let mut buf = BytesMut::new();
    let start = encode_start(&mut buf, VERSION, VERSION);
    buf.put_u64_le(link.dir);
    put_blob(&mut buf, &link.name);
    encode_finish(&mut buf, start);
    bounded(max_bytes, buf)
}

pub fn decode_link(bytes: &Bytes) -> Result<PrimaryLink, DecodeError> {
    let mut input = bytes.clone();
    let frame = decode_start(&mut input, VERSION, "PrimaryLink")?;
    if frame.v < VERSION || !input.is_empty() {
        return Err(invalid("PrimaryLink", "bad frame"));
    }
    let mut body = frame.body;
    let dir = get_u64(&mut body)?;
    let name = get_blob(&mut body)?;
    if name.len() > MAX_NAME {
        return Err(invalid("PrimaryLink", "name"));
    }
    Ok(PrimaryLink { dir, name })
}

pub fn encode_root(image: &RootImage, max_bytes: usize) -> Result<Bytes, StoreError> {
    let mut buf = BytesMut::new();
    let start = encode_start(&mut buf, VERSION, VERSION);
    put_inode(&mut buf, &image.inode);
    buf.put_u64_le(image.seq);
    encode_finish(&mut buf, start);
    bounded(max_bytes, buf)
}

pub fn decode_root(bytes: &Bytes) -> Result<RootImage, DecodeError> {
    let mut input = bytes.clone();
    let frame = decode_start(&mut input, VERSION, "RootImage")?;
    if frame.v < VERSION || !input.is_empty() {
        return Err(invalid("RootImage", "bad frame"));
    }
    let mut body = frame.body;
    Ok(RootImage {
        inode: get_inode(&mut body)?,
        seq: get_u64(&mut body)?,
    })
}

pub fn encode_subtree_root(
    image: &SubtreeRootImage,
    max_bytes: usize,
) -> Result<Bytes, StoreError> {
    check_name(&image.link.name)?;
    let mut buf = BytesMut::new();
    let start = encode_start(&mut buf, VERSION, VERSION);
    put_inode(&mut buf, &image.inode);
    buf.put_u64_le(image.link.dir);
    put_blob(&mut buf, &image.link.name);
    buf.put_u64_le(image.seq);
    encode_finish(&mut buf, start);
    bounded(max_bytes, buf)
}

pub fn decode_subtree_root(bytes: &Bytes) -> Result<SubtreeRootImage, DecodeError> {
    let mut input = bytes.clone();
    let frame = decode_start(&mut input, VERSION, "SubtreeRootImage")?;
    if frame.v < VERSION || !input.is_empty() {
        return Err(invalid("SubtreeRootImage", "bad frame"));
    }
    let mut body = frame.body;
    let inode = get_inode(&mut body)?;
    let dir = get_u64(&mut body)?;
    let name = get_blob(&mut body)?;
    let seq = get_u64(&mut body)?;
    if name.len() > MAX_NAME || !body.is_empty() {
        return Err(invalid("SubtreeRootImage", "body"));
    }
    Ok(SubtreeRootImage {
        inode,
        link: PrimaryLink { dir, name },
        seq,
    })
}

fn check_dir_entry(entry: &DirEntry) -> Result<(), StoreError> {
    if entry.remote_links.len() > MAX_REMOTE_LINKS {
        return Err(StoreError::Capacity);
    }
    for (_, name) in &entry.remote_links {
        check_name(name)?;
    }
    match (entry.primary, &entry.inode) {
        (true, Some(inode)) if inode.ino == entry.ino => Ok(()),
        (false, None) if entry.remote_links.is_empty() => Ok(()),
        _ => Err(StoreError::Corrupt),
    }
}

fn check_name(name: &[u8]) -> Result<(), StoreError> {
    if name.len() > MAX_NAME {
        Err(StoreError::Capacity)
    } else {
        Ok(())
    }
}

fn bounded(max_bytes: usize, buf: BytesMut) -> Result<Bytes, StoreError> {
    if buf.len() > max_bytes {
        Err(StoreError::Capacity)
    } else {
        Ok(buf.freeze())
    }
}

fn put_links(buf: &mut BytesMut, links: &[(u64, Vec<u8>)]) {
    buf.put_u32_le(links.len() as u32);
    for (dir, name) in links {
        buf.put_u64_le(*dir);
        put_blob(buf, name);
    }
}

fn get_links(buf: &mut Bytes) -> Result<Vec<(u64, Vec<u8>)>, DecodeError> {
    let n = get_u32(buf)? as usize;
    if n > MAX_REMOTE_LINKS {
        return Err(invalid("DirEntry", "too many links"));
    }
    let mut links = Vec::with_capacity(n);
    for _ in 0..n {
        let dir = get_u64(buf)?;
        let name = get_blob(buf)?;
        if name.len() > MAX_NAME {
            return Err(invalid("DirEntry", "link name"));
        }
        links.push((dir, name));
    }
    Ok(links)
}

fn put_blob(buf: &mut BytesMut, bytes: &[u8]) {
    buf.put_u32_le(bytes.len() as u32);
    buf.extend_from_slice(bytes);
}

fn get_blob(buf: &mut Bytes) -> Result<Vec<u8>, DecodeError> {
    let n = get_u32(buf)? as usize;
    need(buf, n, "blob")?;
    Ok(buf.split_to(n).to_vec())
}

fn get_u8(buf: &mut Bytes) -> Result<u8, DecodeError> {
    need(buf, 1, "u8")?;
    Ok(buf.get_u8())
}

fn get_u32(buf: &mut Bytes) -> Result<u32, DecodeError> {
    need(buf, 4, "u32")?;
    Ok(buf.get_u32_le())
}

fn get_u64(buf: &mut Bytes) -> Result<u64, DecodeError> {
    need(buf, 8, "u64")?;
    Ok(buf.get_u64_le())
}

fn invalid(what: &'static str, detail: &str) -> DecodeError {
    DecodeError::Invalid {
        what,
        detail: detail.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use engine::durability::LifecycleKind;
    use engine::journal::CompletedRequest;
    use engine::types::{FileLayout, InoRange, Timestamp};

    fn file(ino: u64) -> InodeCore {
        InodeCore::new(ino, 0o100644, 1, 1, Timestamp::new(1, 0))
    }

    fn with_tail(frame: &Bytes, extra: &[u8]) -> Bytes {
        let mut buf = BytesMut::from(frame.as_ref());
        let len = u32::from_le_bytes(buf[2..6].try_into().unwrap()) as usize;
        assert_eq!(buf.len(), 6 + len);
        let new_len = (len + extra.len()) as u32;
        buf[2..6].copy_from_slice(&new_len.to_le_bytes());
        buf.extend_from_slice(extra);
        buf.freeze()
    }

    #[test]
    fn directory_session_job_and_alloc_round_trip_and_skip_a_tail() {
        let entry = DirEntry {
            ino: 0x1000_0000_0042,
            primary: true,
            inode: Some(file(0x1000_0000_0042)),
            remote_links: vec![(7, b"hard".to_vec())],
        };
        let bytes = encode_dir_entry(&entry, 1 << 20).unwrap();
        assert_eq!(decode_dir_entry(&bytes).unwrap(), entry);
        assert_eq!(
            decode_dir_entry(&with_tail(&bytes, &0xdead_beefu32.to_le_bytes())).unwrap(),
            entry
        );
        assert!(encode_dir_entry(&entry, bytes.len() - 1).is_err());
        assert!(encode_dir_entry(&entry, bytes.len()).is_ok());

        let remote = DirEntry {
            ino: 9,
            primary: false,
            inode: None,
            remote_links: vec![],
        };
        let remote_bytes = encode_dir_entry(&remote, 64).unwrap();
        assert_eq!(decode_dir_entry(&remote_bytes).unwrap(), remote);

        let session = SessionState {
            completed: vec![CompletedRequest {
                client: 3,
                session_incarnation: 1,
                tid: 8,
                op: 0x1310,
                result: 0,
                created_ino: Some(9),
                oldest_client_tid: 4,
                reply_target_ino: Some(9),
            }],
            flushes: vec![11],
            oldest_client_tid: 4,
            oldest_flush_tid: 2,
        };
        let session_bytes = encode_session(&session, 1 << 20).unwrap();
        assert_eq!(decode_session(&session_bytes).unwrap(), session);
        assert_eq!(
            decode_session(&with_tail(&session_bytes, &[1, 2, 3, 4])).unwrap(),
            session
        );

        let job = LifecycleIntent {
            id: 5,
            ino: 9,
            kind: LifecycleKind::Purge {
                layouts: vec![FileLayout::default_for_pool(2)],
                max_size: 100,
            },
        };
        let job_bytes = encode_job(&job, 1 << 20).unwrap();
        assert_eq!(decode_job(&job_bytes).unwrap(), job);
        assert_eq!(decode_job(&with_tail(&job_bytes, &[9])).unwrap(), job);

        let alloc = InoAllocState {
            free: vec![InoRange {
                start: 0x1000,
                len: 4,
            }],
            delegated: vec![(
                3,
                InoRange {
                    start: 0x2000,
                    len: 2,
                },
            )],
            floor: 0x3000,
        };
        let alloc_bytes = encode_alloc(&alloc, 1 << 20).unwrap();
        assert_eq!(decode_alloc(&alloc_bytes).unwrap(), alloc);
        assert_eq!(decode_alloc(&with_tail(&alloc_bytes, &[0])).unwrap(), alloc);
        assert!(encode_alloc(&alloc, alloc_bytes.len() - 1).is_err());
    }

    #[test]
    fn keys_links_root_and_seq_round_trip() {
        let low = encode_dentry_key(0, b"z").unwrap();
        let mid = encode_dentry_key(1, b"a").unwrap();
        let high = encode_dentry_key(1, b"b").unwrap();
        assert!(low < mid && mid < high);
        assert_eq!(decode_dentry_key(&mid).unwrap(), (1, b"a".to_vec()));
        assert!(encode_dentry_key(0x0100_0000, b"a").is_err());
        assert!(encode_dentry_key(1, &vec![0; MAX_NAME + 1]).is_err());

        let key = SessionKey {
            client: 3,
            incarnation: 9,
        };
        assert_eq!(decode_session_key(&encode_session_key(&key)).unwrap(), key);
        assert_eq!(decode_id_key(&encode_id_key(0x1000)).unwrap(), 0x1000);
        assert!(encode_id_key(2) < encode_id_key(0x100));

        let link = PrimaryLink {
            dir: 1,
            name: b"file".to_vec(),
        };
        let link_bytes = encode_link(&link, 1 << 20).unwrap();
        assert_eq!(decode_link(&link_bytes).unwrap(), link);
        assert_eq!(decode_link(&with_tail(&link_bytes, &[7])).unwrap(), link);

        let root = RootImage {
            inode: file(1),
            seq: 40,
        };
        let root_bytes = encode_root(&root, 1 << 20).unwrap();
        assert_eq!(decode_root(&root_bytes).unwrap(), root);
        assert_eq!(decode_root(&with_tail(&root_bytes, &[1])).unwrap(), root);

        assert_eq!(decode_seq(&encode_seq(40)).unwrap(), 40);
        let mut long = encode_seq(40).to_vec();
        long.extend_from_slice(&[1, 2, 3, 4]);
        assert_eq!(decode_seq(&long).unwrap(), 40);
        assert!(decode_seq(&[1, 2]).is_err());

        assert_eq!(dir_object(0x1000_0000_0042), "rmds.dir.100000000042");
        assert_eq!(retry_object(0), "rmds.retry.0");
        assert_eq!(cleanup_object(0), "rmds.cleanup.0");
        assert_eq!(meta_object(0), "rmds.meta.0");
        assert_eq!(jobs_object(0), "rmds.jobs.0");
        assert_eq!(root_object(0), "rmds.root.0");
        assert_eq!(stray_object(0), "rmds.stray.0");
        assert_eq!(anchor_object(0), "rmds.anchor.0");
        assert_eq!(openfiles_object(0), "rmds.openfiles.0");
        assert_eq!(SEQ_XATTR, "seq");
    }

    #[test]
    fn a_remote_dentry_cannot_carry_an_inode() {
        let bad = DirEntry {
            ino: 9,
            primary: false,
            inode: Some(file(9)),
            remote_links: vec![],
        };
        assert!(matches!(
            encode_dir_entry(&bad, 1 << 20),
            Err(StoreError::Corrupt)
        ));
        let missing = DirEntry {
            ino: 9,
            primary: true,
            inode: None,
            remote_links: vec![],
        };
        assert!(matches!(
            encode_dir_entry(&missing, 1 << 20),
            Err(StoreError::Corrupt)
        ));
    }
}
