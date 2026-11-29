//! Client sessions and the inode table, with their journal replay
//! (`mds/SessionMap.cc`, `mds/InoTable.cc`, `mds/journal.cc`).
//!
//! A table object may already hold the effect of a journal event. Every event
//! carries the version its change made, and is skipped when the table has it.

use std::collections::{BTreeMap, BTreeSet};

use denc::{Bytes, BytesMut, Decode, DecodeError, Encode, EntityAddr, Result, UTime};
use denc::{decode_exact, encode_versioned};

use crate::journal::{ClientReq, Entity, MetaBlob, entity, pair};
use crate::load::Error;
use crate::wire::{blob, framed, list, put_blob, put_list};

/// `CEPH_ENTITY_TYPE_CLIENT`.
const CLIENT: u8 = 8;

/// `interval_set<inodeno_t>`: start to length, without overlap.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Intervals(pub BTreeMap<u64, u64>);

impl Intervals {
    pub fn contains(&self, x: u64) -> bool {
        self.covers(x, 1)
    }
    /// Whether all of `[start, start + len)` is in the set.
    pub fn covers(&self, start: u64, len: u64) -> bool {
        self.0
            .range(..=start)
            .next_back()
            .is_some_and(|(s, l)| start + len <= s + l)
    }
    fn overlaps(&self, start: u64, len: u64) -> bool {
        self.0
            .range(..start + len)
            .next_back()
            .is_some_and(|(s, l)| s + l > start)
    }
    /// Remove a range that is in the set. False when it is not.
    pub fn erase(&mut self, start: u64, len: u64) -> bool {
        if !self.covers(start, len) {
            return false;
        }
        let Some((&s, &l)) = self.0.range(..=start).next_back() else {
            return false;
        };
        self.0.remove(&s);
        if s < start {
            self.0.insert(s, start - s);
        }
        if start + len < s + l {
            self.0.insert(start + len, s + l - start - len);
        }
        true
    }
    /// Add a range that is not in the set, and join its neighbours.
    pub fn insert(&mut self, mut start: u64, mut len: u64) -> bool {
        if len == 0 || start.checked_add(len).is_none() || self.overlaps(start, len) {
            return false;
        }
        if let Some((&s, &l)) = self.0.range(..start).next_back()
            && s + l == start
        {
            self.0.remove(&s);
            (start, len) = (s, l + len);
        }
        if let Some(l) = self.0.remove(&(start + len)) {
            len += l;
        }
        self.0.insert(start, len);
        true
    }
    pub fn size(&self) -> u64 {
        self.0.values().sum()
    }
}

impl Decode for Intervals {
    fn decode(b: &mut Bytes) -> Result<Self> {
        let mut out = Intervals::default();
        for (s, l) in list(b, pair)? {
            if !out.insert(s, l) {
                return Err(DecodeError::Invalid {
                    what: "interval_set",
                    detail: format!("{s:#x}~{l:#x}"),
                });
            }
        }
        Ok(out)
    }
}

impl Encode for Intervals {
    fn encode(&self, b: &mut BytesMut, f: u64) {
        (self.0.len() as u32).encode(b, f);
        for (s, l) in &self.0 {
            s.encode(b, f);
            l.encode(b, f);
        }
    }
}

/// `client_metadata_t`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Metadata {
    pub kv: Vec<(Vec<u8>, Vec<u8>)>,
    pub features: Vec<u8>,
    pub metrics: Vec<u8>,
}

fn kv(b: &mut Bytes) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    list(b, |b| Ok((blob(b)?, blob(b)?)))
}

impl Decode for Metadata {
    fn decode(b: &mut Bytes) -> Result<Self> {
        framed(b, 3, 0, 0, "client_metadata_t", |v, b| {
            Ok(Metadata {
                kv: kv(b)?,
                features: if v >= 2 { blob(b)? } else { Vec::new() },
                metrics: if v >= 3 {
                    framed(b, 1, 0, 0, "metric_spec_t", |_, b| blob(b))?
                } else {
                    Vec::new()
                },
            })
        })
    }
}

impl Encode for Metadata {
    fn encode(&self, buf: &mut BytesMut, f: u64) {
        encode_versioned(buf, 3, 1, |b| {
            put_list(b, &self.kv, |b, (k, v)| {
                put_blob(b, k);
                put_blob(b, v);
            });
            put_blob(b, &self.features);
            encode_versioned(b, 1, 1, |b| put_blob(b, &self.metrics));
            let _ = f;
        });
    }
}

/// `entity_inst_t`.
pub type Inst = (Entity, EntityAddr);

fn inst(b: &mut Bytes) -> Result<Inst> {
    Ok((entity(b)?, EntityAddr::decode(b)?))
}

/// `session_info_t`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub inst: Inst,
    /// Tid to the inode it created, or 0.
    pub completed_requests: BTreeMap<u64, u64>,
    pub prealloc_inos: Intervals,
    pub completed_flushes: BTreeSet<u64>,
    /// `EntityName`: type and id.
    pub auth_name: (u32, Vec<u8>),
    pub metadata: Metadata,
}

impl Session {
    fn new(inst: Inst) -> Self {
        Session {
            inst,
            completed_requests: BTreeMap::new(),
            prealloc_inos: Intervals::default(),
            completed_flushes: BTreeSet::new(),
            auth_name: (0, Vec::new()),
            metadata: Metadata::default(),
        }
    }
}

impl Decode for Session {
    fn decode(b: &mut Bytes) -> Result<Self> {
        framed(b, 7, 2, 2, "session_info_t", |v, b| {
            let mut s = Session::new(inst(b)?);
            s.completed_requests = if v <= 2 {
                list(b, u64::decode)?.into_iter().map(|t| (t, 0)).collect()
            } else {
                list(b, pair)?.into_iter().collect()
            };
            s.prealloc_inos = Intervals::decode(b)?;
            for (start, len) in Intervals::decode(b)?.0 {
                s.prealloc_inos.insert(start, len);
            }
            if (4..7).contains(&v) {
                s.metadata.kv = kv(b)?;
            }
            if v >= 5 {
                s.completed_flushes = list(b, u64::decode)?.into_iter().collect();
            }
            if v >= 6 {
                s.auth_name = (u32::decode(b)?, blob(b)?);
            }
            if v >= 7 {
                s.metadata = Metadata::decode(b)?;
            }
            Ok(s)
        })
    }
}

impl Encode for Session {
    fn encode(&self, buf: &mut BytesMut, f: u64) {
        encode_versioned(buf, 7, 7, |b| {
            self.inst.0.0.encode(b, f);
            self.inst.0.1.encode(b, f);
            // An MDS stores the current address form.
            self.inst.1.encode(b, u64::MAX);
            (self.completed_requests.len() as u32).encode(b, f);
            for (t, i) in &self.completed_requests {
                t.encode(b, f);
                i.encode(b, f);
            }
            self.prealloc_inos.encode(b, f);
            0u32.encode(b, f);
            (self.completed_flushes.len() as u32).encode(b, f);
            for t in &self.completed_flushes {
                t.encode(b, f);
            }
            self.auth_name.0.encode(b, f);
            put_blob(b, &self.auth_name.1);
            self.metadata.encode(b, f);
        });
    }
}

/// `ESession`.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionEvent {
    pub inst: Inst,
    pub open: bool,
    pub cmapv: u64,
    pub inos_to_free: Intervals,
    pub inotablev: u64,
    pub metadata: Metadata,
    pub inos_to_purge: Intervals,
    pub auth_name: (u32, Vec<u8>),
}

impl SessionEvent {
    pub(crate) fn read(b: &mut Bytes) -> Result<Self> {
        framed(b, 7, 3, 3, "ESession", |v, b| {
            if v >= 2 {
                UTime::decode(b)?;
            }
            let mut e = SessionEvent {
                inst: inst(b)?,
                open: bool::decode(b)?,
                cmapv: u64::decode(b)?,
                inos_to_free: Intervals::decode(b)?,
                inotablev: u64::decode(b)?,
                metadata: Metadata::default(),
                inos_to_purge: Intervals::default(),
                auth_name: (0, Vec::new()),
            };
            if v == 4 {
                e.metadata.kv = kv(b)?;
            } else if v >= 5 {
                e.metadata = Metadata::decode(b)?;
            }
            if v >= 6 {
                e.inos_to_purge = Intervals::decode(b)?;
            }
            if v >= 7 {
                e.auth_name = (u32::decode(b)?, blob(b)?);
            }
            Ok(e)
        })
    }
}

/// `EPurged`.
#[derive(Debug, Clone, PartialEq)]
pub struct PurgedEvent {
    pub inos: Intervals,
    pub inotablev: u64,
}

impl PurgedEvent {
    pub(crate) fn read(b: &mut Bytes) -> Result<Self> {
        framed(b, 1, 0, 0, "EPurged", |_, b| {
            let e = PurgedEvent {
                inos: Intervals::decode(b)?,
                inotablev: u64::decode(b)?,
            };
            let _segment = u64::decode(b)?;
            Ok(e)
        })
    }
}

/// `SessionMap` and `InoTable` of one rank.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tables {
    pub session_version: u64,
    pub sessions: BTreeMap<Entity, Session>,
    pub ino_version: u64,
    pub free: Intervals,
}

fn damaged<T>(what: impl Into<String>) -> std::result::Result<T, Error> {
    Err(Error::Damaged(what.into()))
}

impl Tables {
    /// Read the stored tables of a rank, before replay.
    pub fn read(src: &dyn crate::load::Source, rank: u64) -> std::result::Result<Self, Error> {
        let at = |name: &str| {
            let name = name.to_string();
            move |e| Error::Decode(name, e)
        };
        let name = format!("mds{rank}_sessionmap");
        let header = src
            .omap_header(&name)?
            .filter(|h| !h.is_empty())
            .ok_or_else(|| Error::Unsupported(format!("{name} without a header")))?;
        let session_version = framed(&mut header.clone(), 1, 0, 0, "SessionMap header", |_, b| {
            u64::decode(b)
        })
        .map_err(at(&name))?;
        let mut sessions = BTreeMap::new();
        for (key, value) in src.omap(&name)?.unwrap_or_default() {
            let s: Session = decode_exact(value, "session_info_t").map_err(at(&name))?;
            // The key is the entity name: `client.<id>`.
            let (ty, id) = s.inst.0;
            if ty != CLIENT || key != format!("client.{id}").into_bytes() {
                return damaged(format!("{name}: key {}", String::from_utf8_lossy(&key)));
            }
            sessions.insert(s.inst.0, s);
        }
        let name = format!("mds{rank}_inotable");
        let mut b = src
            .data(&name)?
            .ok_or_else(|| Error::Missing(name.clone()))?;
        let ino_version = u64::decode(&mut b).map_err(at(&name))?;
        let free =
            framed(&mut b, 2, 2, 2, "InoTable", |_, b| Intervals::decode(b)).map_err(at(&name))?;
        Ok(Tables {
            session_version,
            sessions,
            ino_version,
            free,
        })
    }

    /// `ESession::replay`.
    pub fn session(&mut self, e: &SessionEvent) -> std::result::Result<(), Error> {
        if self.session_version < e.cmapv {
            if self.session_version + 1 != e.cmapv {
                return damaged(format!(
                    "session event {} follows table {}",
                    e.cmapv, self.session_version
                ));
            }
            if e.open {
                let s = self
                    .sessions
                    .entry(e.inst.0)
                    .or_insert_with(|| Session::new(e.inst));
                s.metadata = e.metadata.clone();
                if s.auth_name.1.is_empty() {
                    s.auth_name = e.auth_name.clone();
                }
            } else {
                self.sessions.remove(&e.inst.0);
            }
            self.session_version = e.cmapv;
        }
        self.release(&e.inos_to_free, e.inotablev)
    }

    /// `EPurged::replay`.
    pub fn purged(&mut self, e: &PurgedEvent) -> std::result::Result<(), Error> {
        self.release(&e.inos, e.inotablev)
    }

    /// `InoTable::replay_release_ids`.
    fn release(&mut self, inos: &Intervals, version: u64) -> std::result::Result<(), Error> {
        if inos.0.is_empty() || version == 0 || self.ino_version >= version {
            return Ok(());
        }
        for (s, l) in &inos.0 {
            if !self.free.insert(*s, *l) {
                return damaged(format!("release of free inodes {s:#x}~{l}"));
            }
        }
        self.ino_version += 1;
        self.ino_at(version)
    }

    fn ino_at(&self, version: u64) -> std::result::Result<(), Error> {
        if self.ino_version != version {
            return damaged(format!(
                "inode table {} at event {version}",
                self.ino_version
            ));
        }
        Ok(())
    }

    /// The table part of `EMetaBlob::replay`.
    pub fn blob(&mut self, m: &MetaBlob) -> std::result::Result<(), Error> {
        if m.inotablev != 0 && self.ino_version < m.inotablev {
            if m.allocated_ino != 0 {
                if !self.free.erase(m.allocated_ino, 1) {
                    return damaged(format!("inode {:#x} is not free", m.allocated_ino));
                }
                self.ino_version += 1;
            }
            if !m.preallocated_inos.is_empty() {
                for (s, l) in &m.preallocated_inos {
                    if !self.free.erase(*s, *l) {
                        return damaged(format!("inodes {s:#x}~{l} are not free"));
                    }
                }
                self.ino_version += 1;
            }
            self.ino_at(m.inotablev)?;
        }
        if m.sessionmapv != 0 && self.session_version < m.sessionmapv {
            let s = self.sessions.get_mut(&m.client);
            let changes = u64::from(m.used_preallocated_ino != 0)
                + u64::from(!m.preallocated_inos.is_empty());
            if let Some(s) = s {
                if m.used_preallocated_ino != 0
                    && !s.prealloc_inos.0.is_empty()
                    && !s.prealloc_inos.erase(m.used_preallocated_ino, 1)
                {
                    return damaged(format!(
                        "inode {:#x} is not preallocated",
                        m.used_preallocated_ino
                    ));
                }
                for (start, len) in &m.preallocated_inos {
                    if !s.prealloc_inos.insert(*start, *len) {
                        return damaged(format!("inodes {start:#x}~{len} given twice"));
                    }
                }
            }
            self.session_version += changes;
            if self.session_version != m.sessionmapv {
                return damaged(format!(
                    "session table {} at event {}",
                    self.session_version, m.sessionmapv
                ));
            }
        }
        let created = match m.allocated_ino {
            0 => m.used_preallocated_ino,
            i => i,
        };
        for (name, tid, oldest) in clients(&m.client_reqs) {
            if let Some(s) = self.sessions.get_mut(&name) {
                s.completed_requests.insert(tid, created);
                if oldest != 0 {
                    s.completed_requests.retain(|t, _| *t >= oldest);
                }
            }
        }
        for (name, tid, oldest) in clients(&m.client_flushes) {
            if let Some(s) = self.sessions.get_mut(&name) {
                s.completed_flushes.insert(tid);
                if oldest != 0 {
                    s.completed_flushes.retain(|t| *t >= oldest);
                }
            }
        }
        Ok(())
    }
}

fn clients(reqs: &[ClientReq]) -> impl Iterator<Item = ClientReq> {
    reqs.iter().copied().filter(|r| r.0.0 == CLIENT)
}
