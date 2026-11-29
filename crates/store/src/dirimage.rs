//! Directory-object image of one shard (`design/dirstore.md` sections 2–5).
//!
//! The objects are a second on-disk form of [`EngineCheckpoint`]. Startup
//! decodes them into a checkpoint and uses the accepted restore and replay
//! path. [`Fold`] keeps them current from committed WAL records only; it
//! never reads engine memory. C++ equivalents: `CDir::commit` writes dirty
//! dentries, `SessionMap::save` and `InoTable::save` write the small tables,
//! and `LogSegment` expiry moves the journal trim point.
//!
//! Layout of shard `s`:
//!
//! | Object | Omap key | Value |
//! |---|---|---|
//! | `rmds.dir.<ino>` | dentry name | [`DirEntry`]: primary carries the inode |
//! | `rmds.root.<s>` | `inode` (shard 0) | [`RootImage`] of the filesystem root |
//! | `rmds.root.<s>` | inode number | [`SubtreeRootImage`]: a subtree root whose dentry is in another shard |
//! | `rmds.stray.<s>` | inode number | [`DirEntry`] of an unlinked inode |
//! | `rmds.retry.<s>` | session key | [`SessionState`] |
//! | `rmds.cleanup.<s>` | session key | closing sequence |
//! | `rmds.jobs.<s>` | job id | lifecycle intent |
//! | `rmds.meta.<s>` | `alloc`, `next_job_id`, `last_cap_id` | scalars |
//!
//! Omap keys of a directory are names in byte order, as C++ dirfrag omap
//! keys are. The readdir hash order is rebuilt in memory at load. Every
//! object carries the `seq` xattr: the last WAL sequence folded into it.
//! The `expiry` xattr of `rmds.meta.<s>` is the expiry point `E`.

use std::collections::{BTreeMap, BTreeSet};

use bytes::Bytes;
use engine::consts::CEPH_INO_ROOT;
use engine::durability::{
    CheckpointInode, CheckpointSession, EngineCheckpoint, RecoverySemantics, SessionKey,
};
use engine::inode::{Dentry, DentryKey, InodeCore};
use engine::journal::{CompletedRequest, InodeLocation, JournalRecord};
use engine::types::{ClientId, Ino};

use crate::dirobj::{
    DirEntry, PrimaryLink, RootImage, SEQ_XATTR, SessionState, SubtreeRootImage, cleanup_object,
    decode_alloc, decode_dir_entry, decode_id_key, decode_job, decode_root, decode_seq,
    decode_session, decode_session_key, decode_subtree_root, dir_object, encode_alloc,
    encode_dir_entry, encode_id_key, encode_job, encode_root, encode_seq, encode_session,
    encode_session_key, encode_subtree_root, jobs_object, meta_object, retry_object, root_object,
    stray_object,
};
use crate::stable::StoreError;

const ROOT_KEY: &[u8] = b"inode";
const ALLOC_KEY: &[u8] = b"alloc";
const NEXT_JOB_KEY: &[u8] = b"next_job_id";
const LAST_CAP_KEY: &[u8] = b"last_cap_id";
const DIR_PREFIX: &str = "rmds.dir.";
/// Xattr of `rmds.meta.<s>` holding the expiry point `E`. Only
/// [`advance_expiry`] moves it; `seq` on the same object is the last
/// record folded into its omap, like every other object.
pub const EXPIRY_XATTR: &str = "expiry";

/// Contents of one RADOS object as the store sees it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Object {
    pub omap: BTreeMap<Vec<u8>, Bytes>,
    pub xattrs: BTreeMap<String, Bytes>,
}

/// Every directory-store object of one shard, by name.
pub type ObjectSet = BTreeMap<String, Object>;

/// The primary `(dir, name)` of an inode; `None` for the root and strays.
type PrimaryParent = Option<(Ino, Vec<u8>)>;

/// Encode a checkpoint into the objects of `shard`. Conversion and tests
/// use it. Every object gets `seq = covered_seq`.
pub fn encode_image(
    cp: &EngineCheckpoint,
    shard: u64,
    max_value: usize,
) -> Result<ObjectSet, StoreError> {
    if cp.recovery_semantics != RecoverySemantics::RetainedTargets3 {
        return Err(StoreError::UpgradeRequired);
    }
    let scalar = cp.stream_coverage.is_empty()
        || (cp.stream_coverage.len() == 1 && cp.stream_coverage.get(&0) == Some(&cp.covered_seq));
    if !scalar {
        // One stream per shard. Multi-stream coverage is not stored yet.
        return Err(StoreError::UnsupportedVersion);
    }
    let mut set = ObjectSet::new();
    let mut put = |object: String, key: Vec<u8>, value: Bytes| {
        set.entry(object).or_default().omap.insert(key, value);
    };
    let parents: BTreeMap<Ino, &Option<(Ino, Vec<u8>)>> =
        cp.inodes.iter().map(|i| (i.core.ino, &i.parent)).collect();
    for i in &cp.inodes {
        let ino = i.core.ino;
        if ino == CEPH_INO_ROOT {
            let root = RootImage {
                inode: i.core.clone(),
                seq: cp.covered_seq,
            };
            put(
                root_object(shard),
                ROOT_KEY.to_vec(),
                encode_root(&root, max_value)?,
            );
        } else {
            let entry = primary_entry(&i.core);
            let value = encode_dir_entry(&entry, max_value)?;
            match &i.parent {
                // The parent directory belongs to another shard.
                Some((dir, name)) if !parents.contains_key(dir) => {
                    let root = SubtreeRootImage {
                        inode: i.core.clone(),
                        link: PrimaryLink {
                            dir: *dir,
                            name: name.clone(),
                        },
                        seq: cp.covered_seq,
                    };
                    put(
                        root_object(shard),
                        encode_id_key(ino).to_vec(),
                        encode_subtree_root(&root, max_value)?,
                    );
                }
                Some((dir, name)) => put(dir_object(*dir), name.clone(), value),
                None => put(stray_object(shard), encode_id_key(ino).to_vec(), value),
            }
        }
        for (key, dentry) in &i.entries {
            if dentry.primary {
                // The child's own parent link writes this entry.
                let linked = parents.get(&dentry.ino).and_then(|p| p.as_ref());
                if linked != Some(&(ino, key.name.clone())) {
                    return Err(StoreError::Corrupt);
                }
                continue;
            }
            let remote = DirEntry {
                ino: dentry.ino,
                primary: false,
                inode: None,
                remote_links: Vec::new(),
            };
            put(
                dir_object(ino),
                key.name.clone(),
                encode_dir_entry(&remote, max_value)?,
            );
        }
    }
    for s in &cp.sessions {
        let state = SessionState {
            completed: s.completed_requests.clone(),
            flushes: s.completed_flushes.clone(),
            oldest_client_tid: s.oldest_client_tid,
            oldest_flush_tid: s.oldest_flush_tid,
        };
        put(
            retry_object(shard),
            encode_session_key(&s.key).to_vec(),
            encode_session(&state, max_value)?,
        );
    }
    for (key, seq) in &cp.cleanup_receipts {
        put(
            cleanup_object(shard),
            encode_session_key(key).to_vec(),
            encode_seq(*seq),
        );
    }
    for job in &cp.jobs {
        put(
            jobs_object(shard),
            encode_id_key(job.id).to_vec(),
            encode_job(job, max_value)?,
        );
    }
    put(
        meta_object(shard),
        ALLOC_KEY.to_vec(),
        encode_alloc(&cp.ino_alloc, max_value)?,
    );
    put(
        meta_object(shard),
        NEXT_JOB_KEY.to_vec(),
        encode_seq(cp.next_job_id),
    );
    put(
        meta_object(shard),
        LAST_CAP_KEY.to_vec(),
        encode_seq(cp.last_cap_id),
    );
    for object in set.values_mut() {
        object
            .xattrs
            .insert(SEQ_XATTR.to_owned(), encode_seq(cp.covered_seq));
    }
    advance_expiry(&mut set, shard, cp.covered_seq);
    Ok(set)
}

fn primary_entry(core: &InodeCore) -> DirEntry {
    DirEntry {
        ino: core.ino,
        primary: true,
        inode: Some(core.clone()),
        remote_links: Vec::new(),
    }
}

fn corrupt<E>(_: E) -> StoreError {
    StoreError::Corrupt
}

/// Decode the objects of `shard` into a checkpoint at the expiry point.
pub fn decode_image(set: &ObjectSet, shard: u64) -> Result<EngineCheckpoint, StoreError> {
    let meta = set
        .get(&meta_object(shard))
        .ok_or(StoreError::MissingState)?;
    let covered_seq = meta
        .xattrs
        .get(EXPIRY_XATTR)
        .ok_or(StoreError::MissingState)
        .and_then(|v| decode_seq(v).map_err(corrupt))?;
    let scalar = |key: &[u8]| -> Result<u64, StoreError> {
        meta.omap
            .get(key)
            .ok_or(StoreError::MissingState)
            .and_then(|v| decode_seq(v).map_err(corrupt))
    };
    let ino_alloc = meta
        .omap
        .get(ALLOC_KEY)
        .ok_or(StoreError::MissingState)
        .and_then(|v| decode_alloc(v).map_err(corrupt))?;
    let next_job_id = scalar(NEXT_JOB_KEY)?;
    let last_cap_id = scalar(LAST_CAP_KEY)?;

    // Inode images by number, with their primary link.
    let mut cores: BTreeMap<Ino, (InodeCore, PrimaryParent)> = BTreeMap::new();
    // Shard 0 holds the filesystem root. Any shard may hold subtree roots.
    let roots = set.get(&root_object(shard));
    match (shard, roots.and_then(|o| o.omap.get(ROOT_KEY))) {
        (0, Some(v)) => {
            let root = decode_root(v).map_err(corrupt)?;
            if root.inode.ino != CEPH_INO_ROOT {
                return Err(StoreError::Corrupt);
            }
            cores.insert(CEPH_INO_ROOT, (root.inode, None));
        }
        (0, None) => return Err(StoreError::MissingState),
        (_, Some(_)) => return Err(StoreError::Corrupt),
        (_, None) => {}
    }
    for (ino, root) in subtree_roots(set, shard)? {
        let parent = Some((root.link.dir, root.link.name));
        if cores.insert(ino, (root.inode, parent)).is_some() {
            return Err(StoreError::Corrupt);
        }
    }
    if let Some(stray) = set.get(&stray_object(shard)) {
        for (key, value) in &stray.omap {
            let ino = decode_id_key(key).map_err(corrupt)?;
            let entry = decode_dir_entry(value).map_err(corrupt)?;
            let core = entry.inode.filter(|_| entry.primary && entry.ino == ino);
            let core = core.ok_or(StoreError::Corrupt)?;
            if cores.insert(ino, (core, None)).is_some() {
                return Err(StoreError::Corrupt);
            }
        }
    }
    // Directory entries: (dir, name, dentry). Remote targets are resolved
    // after every image is known.
    let mut listed: Vec<(Ino, Vec<u8>, Dentry)> = Vec::new();
    for (name, object) in set.range(DIR_PREFIX.to_owned()..) {
        let Some(hex) = name.strip_prefix(DIR_PREFIX) else {
            break;
        };
        let dir = Ino::from_str_radix(hex, 16).map_err(corrupt)?;
        for (key, value) in &object.omap {
            let entry = decode_dir_entry(value).map_err(corrupt)?;
            listed.push((
                dir,
                key.clone(),
                Dentry {
                    ino: entry.ino,
                    primary: entry.primary,
                },
            ));
            if entry.primary {
                let core = entry.inode.ok_or(StoreError::Corrupt)?;
                let parent = Some((dir, key.clone()));
                if cores.insert(entry.ino, (core, parent)).is_some() {
                    return Err(StoreError::Corrupt);
                }
            }
        }
    }
    let mut entries: BTreeMap<Ino, Vec<(DentryKey, Dentry)>> = BTreeMap::new();
    let mut remote_links: BTreeMap<Ino, BTreeSet<(Ino, Vec<u8>)>> = BTreeMap::new();
    for (dir, name, dentry) in listed {
        let (core, _) = cores.get(&dir).ok_or(StoreError::Corrupt)?;
        if !core.is_dir() || !cores.contains_key(&dentry.ino) {
            return Err(StoreError::Corrupt);
        }
        if !dentry.primary {
            remote_links
                .entry(dentry.ino)
                .or_default()
                .insert((dir, name.clone()));
        }
        let key = DentryKey::new(core.dir_hash, &name);
        entries.entry(dir).or_default().push((key, dentry));
    }
    let inodes = cores
        .into_iter()
        .map(|(ino, (core, parent))| {
            let mut list = entries.remove(&ino).unwrap_or_default();
            list.sort_by(|a, b| a.0.cmp(&b.0));
            CheckpointInode {
                core,
                entries: list,
                parent,
                remote_links: remote_links
                    .remove(&ino)
                    .unwrap_or_default()
                    .into_iter()
                    .collect(),
            }
        })
        .collect();

    let mut sessions = Vec::new();
    if let Some(retry) = set.get(&retry_object(shard)) {
        for (key, value) in &retry.omap {
            let key = decode_session_key(key).map_err(corrupt)?;
            let state = decode_session(value).map_err(corrupt)?;
            sessions.push(CheckpointSession {
                key,
                completed_requests: state.completed,
                completed_flushes: state.flushes,
                oldest_client_tid: state.oldest_client_tid,
                oldest_flush_tid: state.oldest_flush_tid,
            });
        }
    }
    sessions.sort_by_key(|s| s.key.client);
    let mut cleanup_receipts = Vec::new();
    if let Some(cleanup) = set.get(&cleanup_object(shard)) {
        for (key, value) in &cleanup.omap {
            let key = decode_session_key(key).map_err(corrupt)?;
            cleanup_receipts.push((key, decode_seq(value).map_err(corrupt)?));
        }
    }
    cleanup_receipts.sort();
    let mut jobs = Vec::new();
    if let Some(table) = set.get(&jobs_object(shard)) {
        for (key, value) in &table.omap {
            let id = decode_id_key(key).map_err(corrupt)?;
            let job = decode_job(value).map_err(corrupt)?;
            if job.id != id {
                return Err(StoreError::Corrupt);
            }
            jobs.push(job);
        }
    }
    jobs.sort_by_key(|j| j.id);
    Ok(EngineCheckpoint {
        recovery_semantics: RecoverySemantics::RetainedTargets3,
        covered_seq,
        inodes,
        ino_alloc,
        sessions,
        jobs,
        next_job_id,
        last_cap_id,
        cleanup_receipts,
        stream_coverage: BTreeMap::new(),
    })
}

/// Object changes collected by [`Fold`] since the last [`Fold::take`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Delta {
    /// Last WAL sequence folded in. Every touched object gets this `seq`.
    pub seq: u64,
    pub puts: BTreeMap<String, BTreeMap<Vec<u8>, Bytes>>,
    pub removes: BTreeMap<String, BTreeSet<Vec<u8>>>,
    /// Whole objects to delete (removed directories).
    pub deleted: BTreeSet<String>,
}

impl Delta {
    pub fn is_empty(&self) -> bool {
        self.puts.is_empty() && self.removes.is_empty() && self.deleted.is_empty()
    }

    /// Names of every object this delta writes or deletes.
    pub fn objects(&self) -> BTreeSet<String> {
        self.puts
            .keys()
            .chain(self.removes.keys())
            .chain(&self.deleted)
            .cloned()
            .collect()
    }

    fn put(&mut self, object: String, key: Vec<u8>, value: Bytes) {
        if self.deleted.contains(&object) {
            return;
        }
        if let Some(r) = self.removes.get_mut(&object) {
            r.remove(&key);
        }
        self.puts.entry(object).or_default().insert(key, value);
    }

    fn remove(&mut self, object: String, key: Vec<u8>) {
        if self.deleted.contains(&object) {
            return;
        }
        if let Some(p) = self.puts.get_mut(&object) {
            p.remove(&key);
        }
        self.removes.entry(object).or_default().insert(key);
    }

    fn delete(&mut self, object: String) {
        self.puts.remove(&object);
        self.removes.remove(&object);
        self.deleted.insert(object);
    }

    /// Apply to an in-memory object set, as one flush of every object would.
    /// Touched objects get `seq`; the expiry point is not moved.
    pub fn apply(&self, set: &mut ObjectSet) {
        for name in &self.deleted {
            set.remove(name);
        }
        for (name, keys) in &self.removes {
            if let Some(object) = set.get_mut(name) {
                for key in keys {
                    object.omap.remove(key);
                }
            }
        }
        for (name, values) in &self.puts {
            let object = set.entry(name.clone()).or_default();
            for (key, value) in values {
                object.omap.insert(key.clone(), value.clone());
            }
        }
        for name in self.puts.keys().chain(self.removes.keys()) {
            if let Some(object) = set.get_mut(name) {
                object
                    .xattrs
                    .insert(SEQ_XATTR.to_owned(), encode_seq(self.seq));
            }
        }
    }
}

/// Retry state of one session, as `Session` keeps it.
#[derive(Debug, Clone)]
struct RetryShadow {
    incarnation: u64,
    completed: BTreeMap<u64, CompletedRequest>,
    flushes: BTreeSet<u64>,
    durable_oldest_client_tid: u64,
    oldest_flush_tid: u64,
}

impl RetryShadow {
    fn new(incarnation: u64) -> Self {
        RetryShadow {
            incarnation,
            completed: BTreeMap::new(),
            flushes: BTreeSet::new(),
            durable_oldest_client_tid: 0,
            oldest_flush_tid: 0,
        }
    }

    fn state(&self) -> SessionState {
        SessionState {
            completed: self.completed.values().cloned().collect(),
            flushes: self.flushes.iter().copied().collect(),
            oldest_client_tid: self.durable_oldest_client_tid,
            oldest_flush_tid: self.oldest_flush_tid,
        }
    }
}

/// Errors of [`Fold::fold`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FoldError {
    /// Records must arrive in sequence order without gaps.
    OutOfOrder {
        last: u64,
        got: u64,
    },
    /// A record without inode locations cannot be folded. It was written
    /// before stage 2; conversion covers it.
    Unlocated(u64),
    /// A primary dentry was linked without the image of its inode.
    MissingImage {
        seq: u64,
        ino: Ino,
    },
    Store(StoreError),
}

impl From<StoreError> for FoldError {
    fn from(e: StoreError) -> Self {
        FoldError::Store(e)
    }
}

impl std::fmt::Display for FoldError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for FoldError {}

/// Fold committed records into per-object changes. Holds only the small
/// tables in memory (retry state, job id floor, directory inode numbers).
#[derive(Debug, Clone)]
pub struct Fold {
    shard: u64,
    max_value: usize,
    last: u64,
    sessions: BTreeMap<ClientId, RetryShadow>,
    next_job_id: u64,
    dirs: BTreeSet<Ino>,
    delta: Delta,
}

impl Fold {
    /// Start after the state the objects hold (`cp.covered_seq`).
    pub fn new(cp: &EngineCheckpoint, shard: u64, max_value: usize) -> Self {
        let sessions = cp
            .sessions
            .iter()
            .map(|s| {
                let mut shadow = RetryShadow::new(s.key.incarnation);
                shadow.completed = s
                    .completed_requests
                    .iter()
                    .map(|c| (c.tid, c.clone()))
                    .collect();
                shadow.flushes = s.completed_flushes.iter().copied().collect();
                shadow.durable_oldest_client_tid = s.oldest_client_tid;
                shadow.oldest_flush_tid = s.oldest_flush_tid;
                (s.key.client, shadow)
            })
            .collect();
        Fold {
            shard,
            max_value,
            last: cp.covered_seq,
            sessions,
            next_job_id: cp.next_job_id,
            dirs: cp
                .inodes
                .iter()
                .filter(|i| i.core.is_dir())
                .map(|i| i.core.ino)
                .collect(),
            delta: Delta {
                seq: cp.covered_seq,
                ..Delta::default()
            },
        }
    }

    /// Start from objects that may hold part of a flush beyond the expiry
    /// point `E` (a crash between object writes and the expiry update).
    /// Only the small tables are read: the retry state is a join of what
    /// was folded, so folding the WAL tail again over it gives the same
    /// result, and the job id floor only grows.
    pub fn from_objects(set: &ObjectSet, shard: u64, max_value: usize) -> Result<Self, StoreError> {
        let meta = set
            .get(&meta_object(shard))
            .ok_or(StoreError::MissingState)?;
        let expiry = meta
            .xattrs
            .get(EXPIRY_XATTR)
            .ok_or(StoreError::MissingState)
            .and_then(|v| decode_seq(v).map_err(corrupt))?;
        let next_job_id = meta
            .omap
            .get(NEXT_JOB_KEY)
            .ok_or(StoreError::MissingState)
            .and_then(|v| decode_seq(v).map_err(corrupt))?;
        let mut sessions = BTreeMap::new();
        if let Some(retry) = set.get(&retry_object(shard)) {
            for (key, value) in &retry.omap {
                let key = decode_session_key(key).map_err(corrupt)?;
                let state = decode_session(value).map_err(corrupt)?;
                let mut shadow = RetryShadow::new(key.incarnation);
                shadow.completed = state.completed.into_iter().map(|c| (c.tid, c)).collect();
                shadow.flushes = state.flushes.into_iter().collect();
                shadow.durable_oldest_client_tid = state.oldest_client_tid;
                shadow.oldest_flush_tid = state.oldest_flush_tid;
                sessions.insert(key.client, shadow);
            }
        }
        // Every directory inode the objects mention, wherever its image is.
        let mut dirs = BTreeSet::new();
        let mut note = |value: &Bytes| -> Result<(), StoreError> {
            let entry = decode_dir_entry(value).map_err(corrupt)?;
            if let Some(core) = entry.inode
                && core.is_dir()
            {
                dirs.insert(core.ino);
            }
            Ok(())
        };
        for (name, object) in set.range(DIR_PREFIX.to_owned()..) {
            if !name.starts_with(DIR_PREFIX) {
                break;
            }
            object.omap.values().try_for_each(&mut note)?;
        }
        if let Some(stray) = set.get(&stray_object(shard)) {
            stray.omap.values().try_for_each(&mut note)?;
        }
        dirs.extend(closure_roots(set, shard)?);
        Ok(Fold {
            shard,
            max_value,
            last: expiry,
            sessions,
            next_job_id,
            dirs,
            delta: Delta {
                seq: expiry,
                ..Delta::default()
            },
        })
    }

    /// Last sequence folded in.
    pub fn last_seq(&self) -> u64 {
        self.last
    }

    /// The engine's cap id floor, written with the next flush.
    pub fn set_last_cap_id(&mut self, id: u64) {
        let object = meta_object(self.shard);
        self.delta
            .put(object, LAST_CAP_KEY.to_vec(), encode_seq(id));
    }

    /// Fold one committed record. Follows `Engine::apply_record`.
    pub fn fold(&mut self, seq: u64, r: &JournalRecord) -> Result<(), FoldError> {
        if seq != self.last + 1 {
            return Err(FoldError::OutOfOrder {
                last: self.last,
                got: seq,
            });
        }
        if !r.inodes.is_empty() && r.inode_locations.len() != r.inodes.len() {
            return Err(FoldError::Unlocated(seq));
        }
        let shard = self.shard;
        let max = self.max_value;
        for job in &r.lifecycle_intents {
            self.next_job_id = self.next_job_id.max(job.id.saturating_add(1));
            self.delta.put(
                jobs_object(shard),
                encode_id_key(job.id).to_vec(),
                encode_job(job, max)?,
            );
        }
        if !r.lifecycle_intents.is_empty() {
            self.delta.put(
                meta_object(shard),
                NEXT_JOB_KEY.to_vec(),
                encode_seq(self.next_job_id),
            );
        }
        for id in &r.completed_jobs {
            self.delta
                .remove(jobs_object(shard), encode_id_key(*id).to_vec());
        }
        if let Some(alloc) = &r.ino_alloc {
            self.delta.put(
                meta_object(shard),
                ALLOC_KEY.to_vec(),
                encode_alloc(alloc, max)?,
            );
        }
        // Dentries first, in record order. A primary link is written by the
        // image of its inode below, so it must be imaged in this record.
        for d in &r.dentries {
            let object = dir_object(d.dir);
            match d.link {
                Some(link) if link.primary => {
                    if !r.inodes.iter().any(|i| i.ino == link.ino) {
                        return Err(FoldError::MissingImage { seq, ino: link.ino });
                    }
                }
                Some(link) => {
                    let remote = DirEntry {
                        ino: link.ino,
                        primary: false,
                        inode: None,
                        remote_links: Vec::new(),
                    };
                    self.delta
                        .put(object, d.name.clone(), encode_dir_entry(&remote, max)?);
                }
                None => self.delta.remove(object, d.name.clone()),
            }
        }
        for (core, location) in r.inodes.iter().zip(&r.inode_locations) {
            if core.is_dir() {
                self.dirs.insert(core.ino);
            }
            match location {
                InodeLocation::Root => {
                    let root = RootImage {
                        inode: core.clone(),
                        seq,
                    };
                    self.delta.put(
                        root_object(shard),
                        ROOT_KEY.to_vec(),
                        encode_root(&root, max)?,
                    );
                }
                InodeLocation::Primary { dir, name } => {
                    let value = encode_dir_entry(&primary_entry(core), max)?;
                    self.delta.put(dir_object(*dir), name.clone(), value);
                    // A stray never regains a primary link, but keep the
                    // image in exactly one place.
                    self.delta
                        .remove(stray_object(shard), encode_id_key(core.ino).to_vec());
                    self.delta
                        .remove(root_object(shard), encode_id_key(core.ino).to_vec());
                }
                InodeLocation::Stray => {
                    let value = encode_dir_entry(&primary_entry(core), max)?;
                    self.delta
                        .put(stray_object(shard), encode_id_key(core.ino).to_vec(), value);
                    self.delta
                        .remove(root_object(shard), encode_id_key(core.ino).to_vec());
                }
                InodeLocation::SubtreeRoot { dir, name } => {
                    let root = SubtreeRootImage {
                        inode: core.clone(),
                        link: PrimaryLink {
                            dir: *dir,
                            name: name.clone(),
                        },
                        seq,
                    };
                    self.delta.put(
                        root_object(shard),
                        encode_id_key(core.ino).to_vec(),
                        encode_subtree_root(&root, max)?,
                    );
                    self.delta
                        .remove(stray_object(shard), encode_id_key(core.ino).to_vec());
                }
            }
        }
        for ino in &r.purged {
            self.delta
                .remove(stray_object(shard), encode_id_key(*ino).to_vec());
            self.delta
                .remove(root_object(shard), encode_id_key(*ino).to_vec());
            if self.dirs.remove(ino) {
                self.delta.delete(dir_object(*ino));
            }
        }
        if let Some(cr) = &r.completed_request {
            let s = self
                .sessions
                .entry(cr.client)
                .or_insert_with(|| RetryShadow::new(cr.session_incarnation));
            s.durable_oldest_client_tid = s.durable_oldest_client_tid.max(cr.oldest_client_tid);
            let floor = s.durable_oldest_client_tid;
            s.completed.retain(|tid, _| *tid >= floor);
            if cr.tid >= floor {
                s.completed.insert(cr.tid, cr.clone());
            }
            self.put_session(cr.client)?;
        }
        if let Some(cf) = &r.client_flush {
            let s = self
                .sessions
                .entry(cf.client)
                .or_insert_with(|| RetryShadow::new(cf.session_incarnation));
            s.oldest_flush_tid = s.oldest_flush_tid.max(cf.oldest_flush_tid);
            if cf.oldest_flush_tid > 0 {
                s.flushes = s.flushes.split_off(&cf.oldest_flush_tid);
            }
            if cf.tid >= s.oldest_flush_tid {
                s.flushes.insert(cf.tid);
            }
            self.put_session(cf.client)?;
        }
        for key in &r.closed_sessions {
            self.delta.put(
                cleanup_object(shard),
                encode_session_key(key).to_vec(),
                encode_seq(seq),
            );
            if self
                .sessions
                .get(&key.client)
                .is_some_and(|s| s.incarnation == key.incarnation)
            {
                self.sessions.remove(&key.client);
                self.delta
                    .remove(retry_object(shard), encode_session_key(key).to_vec());
            }
        }
        self.last = seq;
        self.delta.seq = seq;
        Ok(())
    }

    fn put_session(&mut self, client: ClientId) -> Result<(), FoldError> {
        let s = &self.sessions[&client];
        let key = SessionKey {
            client,
            incarnation: s.incarnation,
        };
        let value = encode_session(&s.state(), self.max_value)?;
        self.delta.put(
            retry_object(self.shard),
            encode_session_key(&key).to_vec(),
            value,
        );
        Ok(())
    }

    /// The changes folded since the last [`Fold::take`].
    pub fn pending(&self) -> &Delta {
        &self.delta
    }

    /// Take the changes folded so far. The next delta starts empty.
    pub fn take(&mut self) -> Delta {
        let seq = self.delta.seq;
        std::mem::replace(
            &mut self.delta,
            Delta {
                seq,
                ..Delta::default()
            },
        )
    }
}

/// Move the expiry point after every object of a delta is flushed.
pub fn advance_expiry(set: &mut ObjectSet, shard: u64, seq: u64) {
    set.entry(meta_object(shard))
        .or_default()
        .xattrs
        .insert(EXPIRY_XATTR.to_owned(), encode_seq(seq));
}

/// Startup (`design/dirstore.md` section 5). Fold every WAL record after the
/// expiry point into the objects again, move the expiry point to the tail,
/// then decode. Each key the tail touched ends with the value of the last
/// record that touched it, so a flush cut short by a crash is completed.
/// Records at or below the expiry point are skipped; the rest must be
/// contiguous.
pub fn recover(
    set: &mut ObjectSet,
    shard: u64,
    tail: &[(u64, JournalRecord)],
    max_value: usize,
) -> Result<Recovered, FoldError> {
    let mut fold = Fold::from_objects(set, shard, max_value)?;
    for (seq, record) in tail {
        if *seq <= fold.last_seq() {
            continue;
        }
        fold.fold(*seq, record)?;
    }
    let delta = fold.take();
    delta.apply(set);
    // A removed directory whose parent entry was flushed before the crash
    // but whose own object was not deleted is left without an image.
    let mut known: BTreeSet<Ino> = closure_roots(set, shard)?;
    for (name, object) in set.iter() {
        if name.starts_with(DIR_PREFIX) || *name == stray_object(shard) {
            for value in object.omap.values() {
                known.insert(decode_dir_entry(value).map_err(corrupt)?.ino);
            }
        }
    }
    let orphans: Vec<String> = set
        .range(DIR_PREFIX.to_owned()..)
        .take_while(|(name, _)| name.starts_with(DIR_PREFIX))
        .filter(|(name, _)| {
            Ino::from_str_radix(&name[DIR_PREFIX.len()..], 16)
                .is_ok_and(|ino| !known.contains(&ino))
        })
        .map(|(name, _)| name.clone())
        .collect();
    for name in &orphans {
        set.remove(name);
    }
    advance_expiry(set, shard, fold.last_seq());
    Ok(Recovered {
        checkpoint: decode_image(set, shard)?,
        fold,
        orphans,
    })
}

/// Result of [`recover`].
#[derive(Debug)]
pub struct Recovered {
    /// State at the WAL tail, for `Engine::restore`.
    pub checkpoint: EngineCheckpoint,
    /// Continue folding from the tail.
    pub fold: Fold,
    /// Directory objects of removed directories; the caller deletes them.
    pub orphans: Vec<String>,
}

/// Directories whose objects the records write: every dentry's directory,
/// every primary location, and every directory imaged.
pub fn touched_dirs(records: &[(u64, JournalRecord)]) -> BTreeSet<Ino> {
    let mut dirs = BTreeSet::new();
    for (_, r) in records {
        dirs.extend(r.dentries.iter().map(|d| d.dir));
        for (core, location) in r.inodes.iter().zip(&r.inode_locations) {
            if let InodeLocation::Primary { dir, .. } = location {
                dirs.insert(*dir);
            }
            if core.is_dir() {
                dirs.insert(core.ino);
            }
        }
    }
    dirs
}

/// Subtree roots of `shard` by inode number.
fn subtree_roots(set: &ObjectSet, shard: u64) -> Result<Vec<(Ino, SubtreeRootImage)>, StoreError> {
    let Some(object) = set.get(&root_object(shard)) else {
        return Ok(Vec::new());
    };
    let mut roots = Vec::new();
    for (key, value) in &object.omap {
        if key.as_slice() == ROOT_KEY {
            continue;
        }
        let ino = decode_id_key(key).map_err(corrupt)?;
        let root = decode_subtree_root(value).map_err(corrupt)?;
        if root.inode.ino != ino {
            return Err(StoreError::Corrupt);
        }
        roots.push((ino, root));
    }
    Ok(roots)
}

/// Inodes the startup closure starts from: the filesystem root for shard 0
/// and every subtree root of `shard`.
pub fn closure_roots(set: &ObjectSet, shard: u64) -> Result<BTreeSet<Ino>, StoreError> {
    let mut roots: BTreeSet<Ino> = subtree_roots(set, shard)?
        .into_iter()
        .map(|(ino, _)| ino)
        .collect();
    if shard == 0 {
        roots.insert(CEPH_INO_ROOT);
    }
    Ok(roots)
}

/// Every directory inode imaged in the set, including the closure roots.
pub fn dir_inodes(set: &ObjectSet, shard: u64) -> Result<BTreeSet<Ino>, StoreError> {
    let mut dirs = closure_roots(set, shard)?;
    for (name, object) in set {
        if name.starts_with(DIR_PREFIX) || name.starts_with("rmds.stray.") {
            for value in object.omap.values() {
                let entry = decode_dir_entry(value).map_err(corrupt)?;
                if let Some(core) = entry.inode
                    && core.is_dir()
                {
                    dirs.insert(core.ino);
                }
            }
        }
    }
    Ok(dirs)
}
