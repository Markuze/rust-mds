//! Build journal events that change the namespace, as `Server` and
//! `MDCache::predirty_journal_parents` of the C++ MDS do.
//!
//! This is the first part of the write path. It supports create, mkdir,
//! symlink and setattr in directories with one fragment and outside snapshots.
//! Everything else is refused. It only builds bytes: the caller appends them
//! at [`Writer::position`] and must own the rank.

use std::collections::BTreeMap;

use denc::{Bytes, BytesMut, Decode, Encode, UTime, encode_versioned};

use crate::dentry::Fnode;
use crate::inode::{FragInfo, InodeStore, Layout, NOSNAP, NestInfo};
use crate::journal::{DirLump, Event, FullBit, MetaBlob};
use crate::load::{Entry, Error, Journal, Link, Namespace, Source};
use crate::snap::SnapRealm;
use crate::tables::Tables;
use crate::wire::{framed, put_blob};
use crate::{Inode, journal};

const ROOT: u64 = 1;
/// `EMetaBlob::fullbit` states.
const DIRTY: u8 = 1;
const DIRTY_PARENT: u8 = 2;
/// `EMetaBlob::dirlump` states.
const DIR_DIRTY: u32 = 4;
const DIR_NEW: u32 = 8;

const S_IFMT: u32 = 0o170000;
const S_IFDIR: u32 = 0o040000;
const S_IFLNK: u32 = 0o120000;

type Out<T> = Result<T, Error>;

fn refuse<T>(what: impl Into<String>) -> Out<T> {
    Err(Error::Unsupported(what.into()))
}

/// Who asks, and when.
#[derive(Debug, Clone, Copy)]
pub struct Caller {
    pub uid: u32,
    pub gid: u32,
    pub stamp: UTime,
}

/// The attributes `setattr` changes.
#[derive(Debug, Clone, Default)]
pub struct Attrs {
    pub mode: Option<u32>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub mtime: Option<UTime>,
    pub xattrs: Vec<(Vec<u8>, Vec<u8>)>,
}

/// The state of a rank, and the events that changed it since loading.
pub struct Writer {
    pub ns: Namespace,
    pub tables: Tables,
    header: journal::Header,
    /// Journal position of the next entry.
    position: u64,
    /// Primary name of each inode.
    names: BTreeMap<u64, (u64, Vec<u8>)>,
    /// First snapshot id that sees new dentries.
    first: u64,
}

impl Writer {
    pub fn new(src: &dyn Source, ns: Namespace, tables: Tables, journal: &Journal) -> Out<Self> {
        if journal.torn != 0 {
            return refuse("appending after an incomplete entry");
        }
        // A snapshot table change that only the journal holds.
        if journal
            .events
            .iter()
            .any(|(_, e)| matches!(e, Event::Other(42 | 43)))
        {
            return refuse("snapshot table events in the journal");
        }
        if journal.header.stream_format != 1 {
            return refuse("the legacy journal format");
        }
        let name = "mds_snaptable";
        let mut b = src.data(name)?.ok_or_else(|| Error::Missing(name.into()))?;
        let last = (|| {
            let _version = u64::decode(&mut b)?;
            framed(&mut b, 5, 3, 3, "SnapServer", |_, b| u64::decode(b))
        })()
        .map_err(|e| Error::Decode(name.into(), e))?;
        let mut names = BTreeMap::new();
        for (dir, entries) in &ns.dirs {
            for ((n, snap), e) in entries {
                if let Link::Primary(s) = &e.link
                    && *snap == NOSNAP
                {
                    names.insert(s.inode.ino, (*dir, n.clone()));
                }
            }
        }
        Ok(Writer {
            ns,
            tables,
            header: journal.header.clone(),
            position: journal.end,
            names,
            first: last + 1,
        })
    }

    pub fn position(&self) -> u64 {
        self.position
    }

    /// Object number and offset of the next entry.
    pub fn locate(&self) -> Out<(u64, u64)> {
        self.header
            .locate(self.position)
            .map_err(|e| Error::Decode("journal layout".into(), e))
    }

    /// The directory at a path below the root.
    pub fn lookup(&self, path: &str) -> Option<u64> {
        let mut at = ROOT;
        for part in path.split('/').filter(|p| !p.is_empty()) {
            let key = (part.as_bytes().to_vec(), NOSNAP);
            match &self.ns.dirs.get(&at)?.get(&key)?.link {
                Link::Primary(s) => at = s.inode.ino,
                _ => return None,
            }
        }
        Some(at)
    }

    fn store(&self, ino: u64) -> Out<&InodeStore> {
        if let Some(s) = self.ns.roots.get(&ino) {
            return Ok(s);
        }
        let found = self.names.get(&ino).and_then(|(dir, name)| {
            match &self.ns.dirs.get(dir)?.get(&(name.clone(), NOSNAP))?.link {
                Link::Primary(s) => Some(&**s),
                _ => None,
            }
        });
        found.ok_or_else(|| Error::Missing(format!("inode {ino:x}")))
    }

    /// `ino` and its directories up to the root, each one writable here.
    fn chain(&self, mut ino: u64) -> Out<Vec<u64>> {
        let mut out = Vec::new();
        loop {
            let s = self.store(ino)?;
            if s.inode.is_dir() {
                if !s.dirfragtree.is_empty() {
                    return refuse(format!("directory {ino:x} with fragments"));
                }
                if !self.ns.fnodes.contains_key(&(ino, 0)) {
                    return Err(Error::Missing(format!("fnode of {ino:x}")));
                }
            }
            if !s.old_inodes.is_empty() {
                return refuse(format!("inode {ino:x} in a snapshot"));
            }
            if !s.snap_blob.is_empty() {
                let r = SnapRealm::decode(&mut Bytes::from(s.snap_blob.clone()))
                    .map_err(|e| Error::Decode(format!("realm of {ino:x}"), e))?;
                if !r.snaps.is_empty() || !r.past_parent_snaps.is_empty() {
                    return refuse(format!("inode {ino:x} in a snapshot"));
                }
            }
            out.push(ino);
            if ino == ROOT {
                return Ok(out);
            }
            ino = match self.names.get(&ino) {
                Some((dir, _)) => *dir,
                None => return Err(Error::Missing(format!("name of inode {ino:x}"))),
            };
        }
    }

    /// Change `ino` in place and give it the next version of its directory.
    fn change(&mut self, ino: u64, f: impl FnOnce(&mut InodeStore)) -> Out<()> {
        if ino == ROOT {
            let s = self.ns.roots.get_mut(&ROOT);
            let s = s.ok_or_else(|| Error::Missing("root".into()))?;
            f(s);
            s.inode.version += 1;
            return Ok(());
        }
        let (dir, name) = self.names[&ino].clone();
        let version = {
            let fnode = self.ns.fnodes.get_mut(&(dir, 0));
            let fnode = fnode.ok_or_else(|| Error::Missing(format!("fnode of {dir:x}")))?;
            fnode.version += 1;
            fnode.version
        };
        let entry = self
            .ns
            .dirs
            .get_mut(&dir)
            .and_then(|d| d.get_mut(&(name, NOSNAP)));
        match entry.map(|e| &mut e.link) {
            Some(Link::Primary(s)) => {
                f(s);
                s.inode.version = version;
                Ok(())
            }
            _ => Err(Error::Missing(format!("inode {ino:x}"))),
        }
    }

    /// Account `files`, `dirs` in the directory, and recursively up to the
    /// root. The C++ MDS may delay the upper levels; doing all of them now
    /// leaves every `rstat` equal to its `accounted_rstat`.
    fn account(
        &mut self,
        parent: u64,
        (files, dirs, bytes): (i64, i64, i64),
        stamp: UTime,
    ) -> Out<()> {
        for (level, ino) in self.chain(parent)?.into_iter().enumerate() {
            let nest = |n: &mut NestInfo| {
                n.rfiles += files;
                n.rsubdirs += dirs;
                n.rbytes += bytes;
                n.rctime = n.rctime.max_of(stamp);
            };
            let stat = |s: &mut FragInfo| {
                s.nfiles += files;
                s.nsubdirs += dirs;
                s.mtime = s.mtime.max_of(stamp);
                s.change_attr += 1;
            };
            let direct = level == 0;
            if let Some(n) = self.ns.fnodes.get_mut(&(ino, 0)) {
                if n.fragstat != n.accounted_fragstat || n.rstat != n.accounted_rstat {
                    return refuse(format!("directory {ino:x} with pending statistics"));
                }
                n.version += 1;
                if direct {
                    stat(&mut n.fragstat);
                    n.accounted_fragstat = n.fragstat.clone();
                }
                nest(&mut n.rstat);
                n.accounted_rstat = n.rstat.clone();
            }
            self.change(ino, |s| {
                if direct {
                    stat(&mut s.inode.dirstat);
                    s.inode.mtime = s.inode.dirstat.mtime;
                    s.inode.ctime = s.inode.ctime.max_of(stamp);
                    s.inode.change_attr += 1;
                }
                nest(&mut s.inode.rstat);
                s.inode.accounted_rstat = s.inode.rstat.clone();
            })?;
        }
        Ok(())
    }

    fn bit(&self, ino: u64, state: u8) -> Out<FullBit> {
        let s = self.store(ino)?;
        let (name, first, alternate_name, version) = match self.names.get(&ino) {
            Some((dir, name)) if ino != ROOT => {
                let e = &self.ns.dirs[dir][&(name.clone(), NOSNAP)];
                (
                    name.clone(),
                    e.first,
                    e.alternate_name.clone(),
                    s.inode.version,
                )
            }
            _ => (Vec::new(), 2, Vec::new(), 0),
        };
        Ok(FullBit {
            name,
            alternate_name,
            first,
            last: NOSNAP,
            version,
            inode: s.inode.clone(),
            xattrs: s.xattrs.clone(),
            symlink: s.symlink.clone(),
            dirfragtree: s.dirfragtree.clone(),
            snap_blob: s.snap_blob.clone(),
            state,
            old_inodes: Vec::new(),
            oldest_snap: s.oldest_snap,
        })
    }

    /// The blob for a change of `ino` and of every directory above it.
    fn metablob(&self, ino: u64, new: bool) -> Out<MetaBlob> {
        let mut chain = self.chain(ino)?;
        chain.reverse();
        let mut m = MetaBlob {
            lump_order: Vec::new(),
            lumps: Vec::new(),
            // A create changes every level, a setattr only the inode itself.
            roots: vec![self.bit(ROOT, if new { DIRTY } else { 0 })?],
            table_tids: Vec::new(),
            opened_ino: 0,
            allocated_ino: 0,
            used_preallocated_ino: 0,
            preallocated_inos: Vec::new(),
            client: (0, 0),
            inotablev: 0,
            sessionmapv: 0,
            truncate_start: Vec::new(),
            truncate_finish: Vec::new(),
            destroyed_inodes: Vec::new(),
            client_reqs: Vec::new(),
            renamed_dirino: 0,
            renamed_dir_frags: Vec::new(),
            client_flushes: Vec::new(),
        };
        for pair in chain.windows(2) {
            let (dir, child) = (pair[0], pair[1]);
            let dirty = new || child == ino;
            let state = match (dirty, new && child == ino) {
                (_, true) => DIRTY | DIRTY_PARENT,
                (true, _) => DIRTY,
                _ => 0,
            };
            let lump = DirLump {
                fnode: self.ns.fnodes[&(dir, 0)].clone(),
                state: if dirty { DIR_DIRTY } else { 0 },
                full: vec![self.bit(child, state)?],
                remote: Vec::new(),
                null: Vec::new(),
            };
            m.lump_order.push((dir, 0));
            m.lumps.push(((dir, 0), lump));
        }
        if new && self.store(ino)?.inode.is_dir() {
            let lump = DirLump {
                fnode: self.ns.fnodes[&(ino, 0)].clone(),
                state: DirLump::COMPLETE | DIR_DIRTY | DIR_NEW,
                full: Vec::new(),
                remote: Vec::new(),
                null: Vec::new(),
            };
            m.lump_order.push((ino, 0));
            m.lumps.push(((ino, 0), lump));
        }
        // The map is ordered by directory, the order is by depth.
        m.lumps.sort_by_key(|(d, _)| *d);
        Ok(m)
    }

    /// Frame an `EUpdate` as a journal entry and move past it.
    fn entry(&mut self, kind: &str, stamp: UTime, m: &MetaBlob) -> Bytes {
        let mut event = BytesMut::new();
        0u32.encode(&mut event, 0);
        encode_versioned(&mut event, 1, 1, |b| {
            20u32.encode(b, 0);
            encode_versioned(b, 4, 4, |b| {
                stamp.encode(b, 0);
                put_blob(b, kind.as_bytes());
                m.encode(b, 0);
                put_blob(b, &[]);
                0u64.encode(b, 0);
                // No client request: entity name and tid.
                0u8.encode(b, 0);
                0i64.encode(b, 0);
                0u64.encode(b, 0);
                false.encode(b, 0);
            });
        });
        let out = journal::frame_entry(&event, self.position);
        self.position += out.len() as u64;
        out
    }

    /// Create a file, directory or symlink. Returns its inode and the entry.
    /// On an error nothing is changed.
    pub fn create(
        &mut self,
        dir: u64,
        name: &[u8],
        mode: u32,
        target: &[u8],
        layout: &Layout,
        who: Caller,
    ) -> Out<(u64, Bytes)> {
        let kind = match mode & S_IFMT {
            S_IFDIR => "mkdir",
            S_IFLNK => "symlink",
            0o100000 => "openc",
            _ => return refuse(format!("creating mode {mode:o}")),
        };
        if name.is_empty() || name == b"." || name == b".." || name.contains(&b'/') {
            return Err(Error::Damaged("bad name".into()));
        }
        let parent = self.store(dir)?.inode.clone();
        if !parent.is_dir() {
            return Err(Error::Damaged(format!("{dir:x} is not a directory")));
        }
        let entries = self.ns.dirs.get(&dir).into_iter().flatten();
        if entries.clone().any(|((n, s), _)| n == name && *s == NOSNAP) {
            return Err(Error::Damaged("the name exists".into()));
        }
        // Check everything that can fail before the first change.
        for ino in self.chain(dir)? {
            let n = &self.ns.fnodes[&(ino, 0)];
            if n.fragstat != n.accounted_fragstat || n.rstat != n.accounted_rstat {
                return refuse(format!("directory {ino:x} with pending statistics"));
            }
        }
        let Some((&ino, _)) = self.tables.free.0.first_key_value() else {
            return refuse("allocating an inode: none is free");
        };
        let is_dir = mode & S_IFMT == S_IFDIR;
        let setgid = parent.mode & 0o2000 != 0;
        let mut inode = Inode::empty(ino, layout.clone(), who.stamp);
        inode.mode = mode | if setgid && is_dir { 0o2000 } else { 0 };
        inode.uid = who.uid;
        inode.gid = if setgid { parent.gid } else { who.gid };
        if is_dir {
            // CEPH_STR_HASH_RJENKINS; a directory has no layout of its own.
            inode.dir_layout[0] = 2;
            inode.layout = Layout::none();
            inode.rstat.rsubdirs = 1;
            inode.accounted_rstat = inode.rstat.clone();
        } else {
            inode.rstat.rfiles = 1;
            inode.size = target.len() as u64;
            inode.rstat.rbytes = inode.size as i64;
            inode.accounted_rstat = inode.rstat.clone();
        }
        self.tables.free.erase(ino, 1);
        self.tables.ino_version += 1;
        let delta = match is_dir {
            true => (0, 1, 0),
            false => (1, 0, inode.size as i64),
        };
        self.account(dir, delta, who.stamp)?;
        let store = InodeStore {
            inode,
            symlink: target.to_vec(),
            dirfragtree: Vec::new(),
            xattrs: Vec::new(),
            snap_blob: Vec::new(),
            old_inodes: Vec::new(),
            oldest_snap: NOSNAP,
            damage_flags: 0,
        };
        let entry = Entry {
            first: self.first,
            alternate_name: Vec::new(),
            link: Link::Primary(Box::new(store)),
        };
        self.ns
            .dirs
            .entry(dir)
            .or_default()
            .insert((name.to_vec(), NOSNAP), entry);
        self.names.insert(ino, (dir, name.to_vec()));
        self.change(ino, |_| ())?;
        let version = self.store(ino)?.inode.version;
        self.change_backtrace(ino, dir, name, version);
        if is_dir {
            self.ns.dirs.insert(ino, BTreeMap::new());
            self.ns.fnodes.insert((ino, 0), Fnode::empty());
        }
        let mut m = self.metablob(ino, true)?;
        m.allocated_ino = ino;
        m.inotablev = self.tables.ino_version;
        Ok((ino, self.entry(kind, who.stamp, &m)))
    }

    /// The backtrace this event announces (`inode_t::update_backtrace`). The
    /// `DIRTY_PARENT` state makes the MDS store it before the event expires.
    fn change_backtrace(&mut self, _ino: u64, dir: u64, name: &[u8], version: u64) {
        let key = (name.to_vec(), NOSNAP);
        if let Some(e) = self.ns.dirs.get_mut(&dir).and_then(|d| d.get_mut(&key))
            && let Link::Primary(s) = &mut e.link
        {
            s.inode.backtrace_version = version;
        }
    }

    /// Change attributes of an inode below the root.
    pub fn setattr(&mut self, ino: u64, a: &Attrs, stamp: UTime) -> Out<Bytes> {
        if ino == ROOT {
            return refuse("setattr of the root");
        }
        self.chain(ino)?;
        let kind = self.store(ino)?.inode.mode & S_IFMT;
        self.change(ino, |s| {
            let i = &mut s.inode;
            if let Some(m) = a.mode {
                i.mode = kind | m & 0o7777;
            }
            i.uid = a.uid.unwrap_or(i.uid);
            i.gid = a.gid.unwrap_or(i.gid);
            if let Some(t) = a.mtime {
                i.mtime = t;
                i.time_warp_seq += 1;
            }
            i.ctime = i.ctime.max_of(stamp);
            i.change_attr += 1;
            for (k, v) in &a.xattrs {
                s.xattrs.retain(|(x, _)| x != k);
                s.xattrs.push((k.clone(), v.clone()));
                s.xattrs.sort();
                i.xattr_version += 1;
            }
        })?;
        let m = self.metablob(ino, false)?;
        Ok(self.entry("setattr", stamp, &m))
    }
}

/// `utime_t` order.
trait MaxOf {
    fn max_of(self, o: Self) -> Self;
}
impl MaxOf for UTime {
    fn max_of(self, o: Self) -> Self {
        if (o.sec, o.nsec) > (self.sec, self.nsec) {
            o
        } else {
            self
        }
    }
}
