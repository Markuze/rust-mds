//! The MDS journal: `Journaler` (`osdc/Journaler.cc`), `LogEvent` and
//! `EMetaBlob` (`mds/journal.cc`).

use denc::{Buf, Bytes, BytesMut, Decode, DecodeError, Encode, Result, UTime, encode_versioned};

use crate::dentry::Fnode;
use crate::inode::{DirFragTree, Inode, Layout, MAGIC, OldInode, Xattrs};
use crate::inode::{old_inodes, put_old_inodes, put_tree, put_xattrs, tree, xattrs};
use crate::tables::{PurgedEvent, SessionEvent};
use crate::wire::{blob, framed, list, put_blob, put_list};

fn invalid(what: &'static str, detail: impl Into<String>) -> DecodeError {
    DecodeError::Invalid {
        what,
        detail: detail.into(),
    }
}

/// `JournalPointer`: the journal inode in use, and one being written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JournalPointer {
    pub front: u64,
    pub back: u64,
}

impl Decode for JournalPointer {
    fn decode(b: &mut Bytes) -> Result<Self> {
        framed(b, 1, 0, 0, "JournalPointer", |_, b| {
            Ok(JournalPointer {
                front: u64::decode(b)?,
                back: u64::decode(b)?,
            })
        })
    }
}

/// `Journaler::Header`, object `<journal ino>.00000000`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    pub magic: Vec<u8>,
    pub trimmed_pos: u64,
    pub expire_pos: u64,
    pub unused: u64,
    pub write_pos: u64,
    pub layout: Layout,
    /// 0: legacy. 1: resilient, with a sentinel and a start pointer.
    pub stream_format: u8,
}

impl Decode for Header {
    fn decode(b: &mut Bytes) -> Result<Self> {
        framed(b, 2, 2, 2, "Journaler::Header", |v, b| {
            Ok(Header {
                magic: blob(b)?,
                trimmed_pos: u64::decode(b)?,
                expire_pos: u64::decode(b)?,
                unused: u64::decode(b)?,
                write_pos: u64::decode(b)?,
                layout: Layout::decode(b)?,
                stream_format: if v > 1 { u8::decode(b)? } else { 0 },
            })
        })
    }
}

impl Encode for Header {
    /// The layout keeps its legacy form: the C++ code encodes it without the
    /// `FS_FILE_LAYOUT_V2` feature.
    fn encode(&self, buf: &mut BytesMut, f: u64) {
        encode_versioned(buf, 2, 2, |b| {
            put_blob(b, &self.magic);
            self.trimmed_pos.encode(b, f);
            self.expire_pos.encode(b, f);
            self.unused.encode(b, f);
            self.write_pos.encode(b, f);
            self.layout.encode_legacy(b);
            self.stream_format.encode(b, f);
        });
    }
}

impl Header {
    /// Object number and offset in it of a journal position (`Striper`).
    pub fn locate(&self, pos: u64) -> Result<(u64, u64)> {
        let l = &self.layout;
        let (su, sc, os) = (
            u64::from(l.stripe_unit),
            u64::from(l.stripe_count),
            u64::from(l.object_size),
        );
        if su == 0 || sc == 0 || os == 0 || os % su != 0 {
            return Err(invalid("journal layout", format!("{l:?}")));
        }
        let (unit, per_object) = (pos / su, os / su);
        let stripe = unit / sc;
        Ok((
            stripe / per_object * sc + unit % sc,
            stripe % per_object * su + pos % su,
        ))
    }

    pub fn check(&self) -> Result<()> {
        if self.magic != MAGIC {
            return Err(invalid("journal header", "bad magic"));
        }
        if self.stream_format > 1 {
            return Err(invalid("journal header", "unknown stream format"));
        }
        if self.trimmed_pos > self.expire_pos || self.expire_pos > self.write_pos {
            return Err(invalid("journal header", "positions out of order"));
        }
        Ok(())
    }
}

const SENTINEL: u64 = 0x3141_5926_5358_9793;

/// Split the stream that starts at journal position `pos` into entries. The
/// second value is the position after the last whole entry. An incomplete
/// entry at the end is a write that was never acknowledged.
pub fn entries(format: u8, pos: u64, mut b: Bytes) -> Result<(Vec<(u64, Bytes)>, u64)> {
    let mut out = Vec::new();
    let mut at = pos;
    let (prefix, suffix) = if format >= 1 { (12, 8) } else { (4, 0) };
    while b.remaining() >= prefix {
        let mut p = b.clone();
        if format >= 1 && u64::decode(&mut p)? != SENTINEL {
            return Err(invalid("journal entry", format!("bad sentinel at {at:#x}")));
        }
        let n = u32::decode(&mut p)? as usize;
        if p.remaining() < n + suffix {
            break;
        }
        let entry = p.split_to(n);
        if format >= 1 && u64::decode(&mut p)? != at {
            return Err(invalid("journal entry", format!("bad start at {at:#x}")));
        }
        out.push((at, entry));
        at += (prefix + n + suffix) as u64;
        b = p;
    }
    Ok((out, at))
}

/// `JournalStream::write`: one resilient entry at journal position `at`.
pub fn frame_entry(event: &[u8], at: u64) -> Bytes {
    let mut b = BytesMut::new();
    SENTINEL.encode(&mut b, 0);
    put_blob(&mut b, event);
    at.encode(&mut b, 0);
    b.freeze()
}

/// `EMetaBlob::fullbit`: a primary dentry with its inode.
#[derive(Debug, Clone, PartialEq)]
pub struct FullBit {
    pub name: Vec<u8>,
    pub alternate_name: Vec<u8>,
    pub first: u64,
    pub last: u64,
    pub version: u64,
    pub inode: Inode,
    pub xattrs: Xattrs,
    pub symlink: Vec<u8>,
    pub dirfragtree: DirFragTree,
    pub snap_blob: Vec<u8>,
    pub state: u8,
    pub old_inodes: Vec<OldInode>,
    pub oldest_snap: u64,
}

impl Decode for FullBit {
    fn decode(b: &mut Bytes) -> Result<Self> {
        framed(b, 9, 0, 0, "EMetaBlob::fullbit", |v, b| {
            let name = blob(b)?;
            let first = u64::decode(b)?;
            let last = u64::decode(b)?;
            let version = u64::decode(b)?;
            let inode = Inode::decode(b)?;
            let xattrs = xattrs(b)?;
            let symlink = if inode.is_symlink() {
                blob(b)?
            } else {
                Vec::new()
            };
            let (mut dirfragtree, mut snap_blob) = (Vec::new(), Vec::new());
            if inode.is_dir() {
                dirfragtree = tree(b)?;
                snap_blob = blob(b)?;
            }
            let state = u8::decode(b)?;
            let olds = if bool::decode(b)? {
                old_inodes(b)?
            } else {
                Vec::new()
            };
            if !inode.is_dir() {
                snap_blob = blob(b)?;
            }
            Ok(FullBit {
                name,
                first,
                last,
                version,
                inode,
                xattrs,
                symlink,
                dirfragtree,
                snap_blob,
                state,
                old_inodes: olds,
                oldest_snap: u64::decode(b)?,
                alternate_name: if v >= 9 { blob(b)? } else { Vec::new() },
            })
        })
    }
}

impl Encode for FullBit {
    fn encode(&self, buf: &mut BytesMut, f: u64) {
        encode_versioned(buf, 9, 5, |b| {
            put_blob(b, &self.name);
            self.first.encode(b, f);
            self.last.encode(b, f);
            self.version.encode(b, f);
            self.inode.encode(b, f);
            put_xattrs(b, &self.xattrs);
            if self.inode.is_symlink() {
                put_blob(b, &self.symlink);
            }
            if self.inode.is_dir() {
                put_tree(b, &self.dirfragtree);
                put_blob(b, &self.snap_blob);
            }
            self.state.encode(b, f);
            (!self.old_inodes.is_empty()).encode(b, f);
            if !self.old_inodes.is_empty() {
                put_old_inodes(b, &self.old_inodes);
            }
            if !self.inode.is_dir() {
                put_blob(b, &self.snap_blob);
            }
            self.oldest_snap.encode(b, f);
            put_blob(b, &self.alternate_name);
        });
    }
}

/// `EMetaBlob::remotebit`: a hard link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteBit {
    pub name: Vec<u8>,
    pub alternate_name: Vec<u8>,
    pub first: u64,
    pub last: u64,
    pub version: u64,
    pub ino: u64,
    pub d_type: u8,
    pub dirty: bool,
}

impl Decode for RemoteBit {
    fn decode(b: &mut Bytes) -> Result<Self> {
        framed(b, 3, 2, 2, "EMetaBlob::remotebit", |v, b| {
            Ok(RemoteBit {
                name: blob(b)?,
                first: u64::decode(b)?,
                last: u64::decode(b)?,
                version: u64::decode(b)?,
                ino: u64::decode(b)?,
                d_type: u8::decode(b)?,
                dirty: bool::decode(b)?,
                alternate_name: if v >= 3 { blob(b)? } else { Vec::new() },
            })
        })
    }
}

impl Encode for RemoteBit {
    fn encode(&self, buf: &mut BytesMut, f: u64) {
        encode_versioned(buf, 3, 2, |b| {
            put_blob(b, &self.name);
            self.first.encode(b, f);
            self.last.encode(b, f);
            self.version.encode(b, f);
            self.ino.encode(b, f);
            self.d_type.encode(b, f);
            self.dirty.encode(b, f);
            put_blob(b, &self.alternate_name);
        });
    }
}

/// `EMetaBlob::nullbit`: a name that does not exist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NullBit {
    pub name: Vec<u8>,
    pub first: u64,
    pub last: u64,
    pub version: u64,
    pub dirty: bool,
}

impl Decode for NullBit {
    fn decode(b: &mut Bytes) -> Result<Self> {
        framed(b, 2, 2, 2, "EMetaBlob::nullbit", |_, b| {
            Ok(NullBit {
                name: blob(b)?,
                first: u64::decode(b)?,
                last: u64::decode(b)?,
                version: u64::decode(b)?,
                dirty: bool::decode(b)?,
            })
        })
    }
}

impl Encode for NullBit {
    fn encode(&self, buf: &mut BytesMut, f: u64) {
        encode_versioned(buf, 2, 2, |b| {
            put_blob(b, &self.name);
            self.first.encode(b, f);
            self.last.encode(b, f);
            self.version.encode(b, f);
            self.dirty.encode(b, f);
        });
    }
}

/// `EMetaBlob::dirlump`: changes of one directory fragment.
#[derive(Debug, Clone, PartialEq)]
pub struct DirLump {
    pub fnode: Fnode,
    pub state: u32,
    pub full: Vec<FullBit>,
    pub remote: Vec<RemoteBit>,
    pub null: Vec<NullBit>,
}

impl DirLump {
    pub const COMPLETE: u32 = 1 << 1;
    pub const IMPORTING: u32 = 1 << 4;
}

impl Decode for DirLump {
    fn decode(b: &mut Bytes) -> Result<Self> {
        framed(b, 2, 2, 2, "EMetaBlob::dirlump", |_, b| {
            let fnode = Fnode::decode(b)?;
            let state = u32::decode(b)?;
            let counts = [u32::decode(b)?, u32::decode(b)?, u32::decode(b)?];
            let mut bits = Bytes::from(blob(b)?);
            let lump = DirLump {
                fnode,
                state,
                full: list(&mut bits, FullBit::decode)?,
                remote: list(&mut bits, RemoteBit::decode)?,
                null: list(&mut bits, NullBit::decode)?,
            };
            let got = [lump.full.len(), lump.remote.len(), lump.null.len()];
            if bits.has_remaining() || got.map(|n| n as u32) != counts {
                return Err(invalid("EMetaBlob::dirlump", "dentry counts"));
            }
            Ok(lump)
        })
    }
}

impl Encode for DirLump {
    fn encode(&self, buf: &mut BytesMut, f: u64) {
        encode_versioned(buf, 2, 2, |b| {
            self.fnode.encode(b, f);
            self.state.encode(b, f);
            (self.full.len() as u32).encode(b, f);
            (self.remote.len() as u32).encode(b, f);
            (self.null.len() as u32).encode(b, f);
            let mut bits = BytesMut::new();
            put_list(&mut bits, &self.full, |b, x| x.encode(b, f));
            put_list(&mut bits, &self.remote, |b, x| x.encode(b, f));
            put_list(&mut bits, &self.null, |b, x| x.encode(b, f));
            put_blob(b, &bits);
        });
    }
}

/// `dirfrag_t`: directory inode and fragment.
pub type DirFrag = (u64, u32);
/// `entity_name_t`.
pub type Entity = (u8, i64);
/// `metareqid_t` and the tid up to which the client has forgotten its calls.
pub type ClientReq = (Entity, u64, u64);

pub(crate) fn pair(b: &mut Bytes) -> Result<(u64, u64)> {
    Ok((u64::decode(b)?, u64::decode(b)?))
}
pub(crate) fn entity(b: &mut Bytes) -> Result<Entity> {
    Ok((u8::decode(b)?, i64::decode(b)?))
}
fn dirfrag(b: &mut Bytes) -> Result<(u64, u32)> {
    Ok((u64::decode(b)?, u32::decode(b)?))
}
fn client_req(b: &mut Bytes) -> Result<ClientReq> {
    Ok((entity(b)?, u64::decode(b)?, u64::decode(b)?))
}

/// `EMetaBlob`: the metadata changes of one event.
#[derive(Debug, Clone, PartialEq)]
pub struct MetaBlob {
    pub lump_order: Vec<(u64, u32)>,
    pub lumps: Vec<((u64, u32), DirLump)>,
    pub roots: Vec<FullBit>,
    pub table_tids: Vec<(u8, u64)>,
    pub opened_ino: u64,
    pub allocated_ino: u64,
    pub used_preallocated_ino: u64,
    /// (start, length)
    pub preallocated_inos: Vec<(u64, u64)>,
    pub client: Entity,
    pub inotablev: u64,
    pub sessionmapv: u64,
    pub truncate_start: Vec<u64>,
    pub truncate_finish: Vec<(u64, u64)>,
    pub destroyed_inodes: Vec<u64>,
    pub client_reqs: Vec<ClientReq>,
    pub renamed_dirino: u64,
    pub renamed_dir_frags: Vec<u32>,
    pub client_flushes: Vec<ClientReq>,
}

impl Decode for MetaBlob {
    fn decode(b: &mut Bytes) -> Result<Self> {
        framed(b, 8, 5, 5, "EMetaBlob", |v, b| {
            let lump_order = list(b, dirfrag)?;
            let lumps = list(b, |b| Ok((dirfrag(b)?, DirLump::decode(b)?)))?;
            let roots = if v >= 4 {
                list(b, FullBit::decode)?
            } else {
                let mut r = Bytes::from(blob(b)?);
                let mut roots = Vec::new();
                if r.has_remaining() {
                    roots.push(FullBit::decode(&mut r)?);
                }
                roots
            };
            let mut m = MetaBlob {
                lump_order,
                lumps,
                roots,
                table_tids: list(b, |b| Ok((u8::decode(b)?, u64::decode(b)?)))?,
                opened_ino: u64::decode(b)?,
                allocated_ino: u64::decode(b)?,
                used_preallocated_ino: u64::decode(b)?,
                preallocated_inos: list(b, pair)?,
                client: entity(b)?,
                inotablev: u64::decode(b)?,
                sessionmapv: u64::decode(b)?,
                truncate_start: list(b, u64::decode)?,
                truncate_finish: list(b, pair)?,
                destroyed_inodes: list(b, u64::decode)?,
                client_reqs: if v >= 2 {
                    list(b, client_req)?
                } else {
                    list(b, |b| Ok((entity(b)?, u64::decode(b)?, 0)))?
                },
                renamed_dirino: 0,
                renamed_dir_frags: Vec::new(),
                client_flushes: Vec::new(),
            };
            if v >= 3 {
                m.renamed_dirino = u64::decode(b)?;
                m.renamed_dir_frags = list(b, u32::decode)?;
            }
            if v >= 6 {
                let _unused = (i64::decode(b)?, bool::decode(b)?);
            }
            if v >= 8 {
                m.client_flushes = list(b, client_req)?;
            }
            Ok(m)
        })
    }
}

impl Encode for MetaBlob {
    fn encode(&self, buf: &mut BytesMut, f: u64) {
        encode_versioned(buf, 8, 5, |b| {
            let put_dirfrag = |b: &mut BytesMut, d: &(u64, u32)| {
                d.0.encode(b, f);
                d.1.encode(b, f);
            };
            let put_pair = |b: &mut BytesMut, p: &(u64, u64)| {
                p.0.encode(b, f);
                p.1.encode(b, f);
            };
            let put_req = |b: &mut BytesMut, r: &ClientReq| {
                r.0.0.encode(b, f);
                r.0.1.encode(b, f);
                r.1.encode(b, f);
                r.2.encode(b, f);
            };
            put_list(b, &self.lump_order, put_dirfrag);
            put_list(b, &self.lumps, |b, (d, l)| {
                put_dirfrag(b, d);
                l.encode(b, f);
            });
            put_list(b, &self.roots, |b, r| r.encode(b, f));
            put_list(b, &self.table_tids, |b, (t, tid)| {
                t.encode(b, f);
                tid.encode(b, f);
            });
            self.opened_ino.encode(b, f);
            self.allocated_ino.encode(b, f);
            self.used_preallocated_ino.encode(b, f);
            put_list(b, &self.preallocated_inos, put_pair);
            self.client.0.encode(b, f);
            self.client.1.encode(b, f);
            self.inotablev.encode(b, f);
            self.sessionmapv.encode(b, f);
            put_list(b, &self.truncate_start, |b, i| i.encode(b, f));
            put_list(b, &self.truncate_finish, put_pair);
            put_list(b, &self.destroyed_inodes, |b, i| i.encode(b, f));
            put_list(b, &self.client_reqs, put_req);
            self.renamed_dirino.encode(b, f);
            put_list(b, &self.renamed_dir_frags, |b, x| x.encode(b, f));
            (-1i64).encode(b, f);
            false.encode(b, f);
            put_list(b, &self.client_flushes, put_req);
        });
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct FragmentEvent {
    pub op: u8,
    pub ino: u64,
    pub basefrag: u32,
    pub bits: i32,
    pub blob: MetaBlob,
}

/// A journal event, as far as the namespace needs it.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    SubtreeMap {
        blob: MetaBlob,
        /// Subtree roots this rank owns, with their bounds.
        subtrees: Vec<(DirFrag, Vec<DirFrag>)>,
        ambiguous: Vec<(u64, u32)>,
        expire_pos: u64,
    },
    Update {
        kind: Vec<u8>,
        blob: MetaBlob,
        had_peers: bool,
    },
    Open(MetaBlob),
    Fragment(FragmentEvent),
    Session(SessionEvent),
    Purged(PurgedEvent),
    /// Tables, padding and segment marks: no namespace change.
    Other(u32),
    /// Multi-rank events and journal resets. Replay does not support them.
    Unsupported(u32),
}

fn body(b: &mut Bytes, ty: u32) -> Result<Event> {
    Ok(match ty {
        2 | 50 => framed(b, 6, 5, 5, "ESubtreeMap", |v, b| {
            if v >= 2 {
                UTime::decode(b)?;
            }
            Ok(Event::SubtreeMap {
                blob: MetaBlob::decode(b)?,
                subtrees: list(b, |b| Ok((dirfrag(b)?, list(b, dirfrag)?)))?,
                ambiguous: if v >= 4 {
                    list(b, dirfrag)?
                } else {
                    Vec::new()
                },
                expire_pos: if v >= 3 { u64::decode(b)? } else { 0 },
            })
        })?,
        20 => framed(b, 4, 4, 4, "EUpdate", |v, b| {
            if v >= 2 {
                UTime::decode(b)?;
            }
            let kind = blob(b)?;
            let m = MetaBlob::decode(b)?;
            let _client_map = blob(b)?;
            if v >= 3 {
                u64::decode(b)?;
            }
            let _reqid = (entity(b)?, u64::decode(b)?);
            Ok(Event::Update {
                kind,
                blob: m,
                had_peers: bool::decode(b)?,
            })
        })?,
        22 => framed(b, 3, 3, 3, "EOpen", |v, b| {
            if v >= 2 {
                UTime::decode(b)?;
            }
            Ok(Event::Open(MetaBlob::decode(b)?))
        })?,
        6 => framed(b, 5, 4, 4, "EFragment", |v, b| {
            if v >= 2 {
                UTime::decode(b)?;
            }
            Ok(Event::Fragment(FragmentEvent {
                op: if v >= 3 { u8::decode(b)? } else { 0 },
                ino: u64::decode(b)?,
                basefrag: u32::decode(b)?,
                bits: i32::decode(b)?,
                blob: MetaBlob::decode(b)?,
            }))
        })?,
        10 => Event::Session(SessionEvent::read(b)?),
        24 => Event::Purged(PurgedEvent::read(b)?),
        // Committed, table client and server,
        // no-op, segment, lid.
        23 | 42 | 43 | 51 | 100 | 101 => Event::Other(ty),
        // Export, import start and finish, reset, peer update, forced session
        // opens (an import or a peer asked for them).
        3 | 4 | 5 | 9 | 11 | 12 | 21 => Event::Unsupported(ty),
        _ => return Err(invalid("LogEvent", format!("type {ty}"))),
    })
}

/// `LogEvent::decode_event`.
pub fn decode_event(mut b: Bytes) -> Result<Event> {
    match u32::decode(&mut b)? {
        0 => framed(&mut b, 1, 0, 0, "LogEvent", |_, b| {
            let ty = u32::decode(b)?;
            body(b, ty)
        }),
        ty => body(&mut b, ty),
    }
}
