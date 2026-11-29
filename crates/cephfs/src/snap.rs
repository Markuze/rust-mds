//! Snapshot realms: `sr_t` and `SnapInfo` (`mds/snap.cc`), and reading the
//! namespace as a snapshot saw it.

use std::collections::BTreeMap;

use denc::{Bytes, BytesMut, Decode, Encode, Result, UTime, encode_versioned};

use crate::inode::{InodeStore, NOSNAP, Xattrs};
use crate::load::{Entry, Link, Namespace};
use crate::wire::{blob, framed, list, put_blob, put_list};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapInfo {
    pub snapid: u64,
    pub ino: u64,
    pub stamp: UTime,
    pub name: Vec<u8>,
    pub metadata: Vec<(Vec<u8>, Vec<u8>)>,
    pub alternate_name: Vec<u8>,
}

impl Decode for SnapInfo {
    fn decode(b: &mut Bytes) -> Result<Self> {
        framed(b, 4, 2, 2, "SnapInfo", |v, b| {
            Ok(SnapInfo {
                snapid: u64::decode(b)?,
                ino: u64::decode(b)?,
                stamp: UTime::decode(b)?,
                name: blob(b)?,
                metadata: if v >= 3 {
                    list(b, |b| Ok((blob(b)?, blob(b)?)))?
                } else {
                    Vec::new()
                },
                alternate_name: if v >= 4 { blob(b)? } else { Vec::new() },
            })
        })
    }
}

impl Encode for SnapInfo {
    fn encode(&self, buf: &mut BytesMut, f: u64) {
        encode_versioned(buf, 4, 2, |b| {
            self.snapid.encode(b, f);
            self.ino.encode(b, f);
            self.stamp.encode(b, f);
            put_blob(b, &self.name);
            put_list(b, &self.metadata, |b, (k, v)| {
                put_blob(b, k);
                put_blob(b, v);
            });
            put_blob(b, &self.alternate_name);
        });
    }
}

/// `sr_t`: the snapshots of a directory tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapRealm {
    pub seq: u64,
    pub created: u64,
    pub last_created: u64,
    pub last_destroyed: u64,
    pub current_parent_since: u64,
    pub snaps: Vec<(u64, SnapInfo)>,
    /// last, then inode and first (`snaplink_t`).
    pub past_parents: Vec<(u64, u64, u64)>,
    pub past_parent_snaps: Vec<u64>,
    pub flags: u32,
    pub last_modified: UTime,
    pub change_attr: u64,
}

/// `sr_t::SNAPDIR_VISIBILITY`.
const VISIBLE: u32 = 4;

impl Decode for SnapRealm {
    fn decode(b: &mut Bytes) -> Result<Self> {
        framed(b, 6, 4, 4, "sr_t", |v, b| {
            if v == 2 {
                u8::decode(b)?;
            }
            let mut r = SnapRealm {
                seq: u64::decode(b)?,
                created: u64::decode(b)?,
                last_created: u64::decode(b)?,
                last_destroyed: u64::decode(b)?,
                current_parent_since: u64::decode(b)?,
                snaps: list(b, |b| Ok((u64::decode(b)?, SnapInfo::decode(b)?)))?,
                past_parents: list(b, |b| {
                    let last = u64::decode(b)?;
                    framed(b, 2, 2, 2, "snaplink_t", |_, b| {
                        Ok((last, u64::decode(b)?, u64::decode(b)?))
                    })
                })?,
                past_parent_snaps: if v >= 5 {
                    list(b, u64::decode)?
                } else {
                    Vec::new()
                },
                flags: if v >= 6 { u32::decode(b)? } else { 0 },
                last_modified: UTime::default(),
                change_attr: 0,
            };
            if v >= 7 {
                r.last_modified = UTime::decode(b)?;
                r.change_attr = u64::decode(b)?;
            }
            if v < 8 {
                r.flags |= VISIBLE;
            }
            Ok(r)
        })
    }
}

impl Encode for SnapRealm {
    fn encode(&self, buf: &mut BytesMut, f: u64) {
        encode_versioned(buf, 8, 4, |b| {
            self.seq.encode(b, f);
            self.created.encode(b, f);
            self.last_created.encode(b, f);
            self.last_destroyed.encode(b, f);
            self.current_parent_since.encode(b, f);
            put_list(b, &self.snaps, |b, (id, s)| {
                id.encode(b, f);
                s.encode(b, f);
            });
            put_list(b, &self.past_parents, |b, (last, ino, first)| {
                last.encode(b, f);
                encode_versioned(b, 2, 2, |b| {
                    ino.encode(b, f);
                    first.encode(b, f);
                });
            });
            put_list(b, &self.past_parent_snaps, |b, s| s.encode(b, f));
            self.flags.encode(b, f);
            self.last_modified.encode(b, f);
            self.change_attr.encode(b, f);
        });
    }
}

/// The inode of `s` as snapshot `snap` saw it (`CInode::pick_old_inode`).
pub fn version_at(s: &InodeStore, snap: u64) -> (&crate::Inode, &Xattrs) {
    match s
        .old_inodes
        .iter()
        .find(|o| o.first <= snap && snap <= o.last)
    {
        Some(o) if snap != NOSNAP => (&o.inode, &o.xattrs),
        _ => (&s.inode, &s.xattrs),
    }
}

/// Find inodes by number, at a snapshot or at the head (`NOSNAP`).
pub struct Inodes<'a>(BTreeMap<u64, Vec<(u64, u64, &'a InodeStore)>>);

impl<'a> Inodes<'a> {
    pub fn new(ns: &'a Namespace) -> Self {
        let mut m: BTreeMap<u64, Vec<_>> = BTreeMap::new();
        for (ino, s) in &ns.roots {
            m.entry(*ino).or_default().push((0, NOSNAP, s));
        }
        for ((_, last), e) in ns.dirs.values().flatten() {
            if let Link::Primary(s) = &e.link {
                m.entry(s.inode.ino).or_default().push((e.first, *last, s));
            }
        }
        Inodes(m)
    }

    pub fn get(&self, ino: u64, snap: u64) -> Option<&'a InodeStore> {
        let all = self.0.get(&ino)?;
        let covers = |x: &&(u64, u64, &'a InodeStore)| x.0 <= snap && snap <= x.1;
        // A head inode keeps its older versions itself.
        let head = |x: &&(u64, u64, &'a InodeStore)| x.1 == NOSNAP;
        Some(all.iter().find(covers).or_else(|| all.iter().find(head))?.2)
    }
}

/// The entries of a directory at `snap`: names with their inode.
pub fn list_at<'a>(
    ns: &'a Namespace,
    inodes: &Inodes<'a>,
    dir: u64,
    snap: u64,
) -> Vec<(&'a [u8], Option<&'a InodeStore>)> {
    let covers = |(k, e): &(&'a (Vec<u8>, u64), &'a Entry)| e.first <= snap && snap <= k.1;
    ns.dirs
        .get(&dir)
        .into_iter()
        .flatten()
        .filter(covers)
        .map(|((name, _), e)| {
            let inode = match &e.link {
                Link::Primary(s) => Some(&**s),
                Link::Remote { ino, .. } => inodes.get(*ino, snap),
                Link::Null => None,
            };
            (name.as_slice(), inode)
        })
        .collect()
}
