//! Directory objects `<ino>.<frag>` in the metadata pool: the omap header is an
//! `fnode_t`, and every omap entry is a dentry (`mds/CDir.cc`).

use denc::{Bytes, BytesMut, Decode, DecodeError, Encode, Result, UTime, encode_versioned};

use crate::inode::{FragInfo, InodeStore, NOSNAP, NestInfo};
use crate::wire::{blob, framed, put_blob};

/// `dentry_key_t::decode_helper`: `<name>_head` or `<name>_<snapid hex>`.
pub fn parse_key(key: &[u8]) -> Result<(&[u8], u64)> {
    let bad = || DecodeError::Invalid {
        what: "dentry key",
        detail: String::from_utf8_lossy(key).into_owned(),
    };
    let at = key.iter().rposition(|c| *c == b'_').ok_or_else(bad)?;
    let (name, snap) = (&key[..at], &key[at + 1..]);
    if snap == b"head" {
        return Ok((name, NOSNAP));
    }
    let hex = std::str::from_utf8(snap).map_err(|_| bad())?;
    Ok((name, u64::from_str_radix(hex, 16).map_err(|_| bad())?))
}

/// `dentry_key_t::encode`.
pub fn make_key(name: &[u8], snap: u64) -> Vec<u8> {
    let mut k = name.to_vec();
    if snap == NOSNAP {
        k.extend_from_slice(b"_head");
    } else {
        k.extend_from_slice(format!("_{snap:x}").as_bytes());
    }
    k
}

#[derive(Debug, Clone, PartialEq)]
pub enum DentryValue {
    Primary(Box<InodeStore>),
    /// A hard link: the inode is at its primary dentry.
    Remote {
        ino: u64,
        d_type: u8,
    },
}

/// One dentry value (`CDir::_load_dentry`, `CDir::_omap_commit_ops`).
#[derive(Debug, Clone, PartialEq)]
pub struct Dentry {
    pub first: u64,
    pub alternate_name: Vec<u8>,
    pub value: DentryValue,
}

impl Decode for Dentry {
    fn decode(b: &mut Bytes) -> Result<Self> {
        let first = u64::decode(b)?;
        let marker = u8::decode(b)?;
        let mut alternate_name = Vec::new();
        let value = match marker {
            b'i' => framed(b, 2, 0, 0, "primary dentry", |v, b| {
                if v >= 2 {
                    alternate_name = blob(b)?;
                }
                Ok(DentryValue::Primary(Box::new(InodeStore::decode(b)?)))
            })?,
            // `InodeStore::decode_bare(bl)` takes the current version.
            b'I' => DentryValue::Primary(Box::new(InodeStore::decode_bare(b, 5)?)),
            b'l' => framed(b, 2, 0, 0, "remote dentry", |v, b| {
                let ino = u64::decode(b)?;
                let d_type = u8::decode(b)?;
                if v >= 2 {
                    alternate_name = blob(b)?;
                }
                Ok(DentryValue::Remote { ino, d_type })
            })?,
            b'L' => DentryValue::Remote {
                ino: u64::decode(b)?,
                d_type: u8::decode(b)?,
            },
            other => {
                return Err(DecodeError::Invalid {
                    what: "dentry marker",
                    detail: format!("{other:#x}"),
                });
            }
        };
        Ok(Dentry {
            first,
            alternate_name,
            value,
        })
    }
}

impl Encode for Dentry {
    fn encode(&self, b: &mut BytesMut, f: u64) {
        self.first.encode(b, f);
        match &self.value {
            DentryValue::Primary(i) => {
                b'i'.encode(b, f);
                encode_versioned(b, 2, 1, |b| {
                    put_blob(b, &self.alternate_name);
                    i.encode(b, f);
                });
            }
            DentryValue::Remote { ino, d_type } => {
                b'l'.encode(b, f);
                encode_versioned(b, 2, 1, |b| {
                    ino.encode(b, f);
                    d_type.encode(b, f);
                    put_blob(b, &self.alternate_name);
                });
            }
        }
    }
}

/// `fnode_t` (`mds/mdstypes.cc`), the header of a directory object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fnode {
    pub version: u64,
    pub snap_purged_thru: u64,
    pub fragstat: FragInfo,
    pub accounted_fragstat: FragInfo,
    pub rstat: NestInfo,
    pub accounted_rstat: NestInfo,
    pub damage_flags: u32,
    pub recursive_scrub: (u64, UTime),
    pub localized_scrub: (u64, UTime),
}

impl Fnode {
    /// The fragment of a new directory.
    pub fn empty() -> Self {
        Fnode {
            version: 1,
            snap_purged_thru: 0,
            fragstat: FragInfo::default(),
            accounted_fragstat: FragInfo::default(),
            rstat: NestInfo::default(),
            accounted_rstat: NestInfo::default(),
            damage_flags: 0,
            recursive_scrub: Default::default(),
            localized_scrub: Default::default(),
        }
    }
}

impl Decode for Fnode {
    fn decode(b: &mut Bytes) -> Result<Self> {
        framed(b, 3, 2, 2, "fnode_t", |v, b| {
            let mut n = Fnode {
                version: u64::decode(b)?,
                snap_purged_thru: u64::decode(b)?,
                fragstat: FragInfo::decode(b)?,
                accounted_fragstat: FragInfo::decode(b)?,
                rstat: NestInfo::decode(b)?,
                accounted_rstat: NestInfo::decode(b)?,
                damage_flags: 0,
                recursive_scrub: Default::default(),
                localized_scrub: Default::default(),
            };
            if v >= 3 {
                n.damage_flags = u32::decode(b)?;
            }
            if v >= 4 {
                n.recursive_scrub = (u64::decode(b)?, UTime::decode(b)?);
                n.localized_scrub = (u64::decode(b)?, UTime::decode(b)?);
            }
            Ok(n)
        })
    }
}

impl Encode for Fnode {
    fn encode(&self, buf: &mut BytesMut, f: u64) {
        encode_versioned(buf, 4, 3, |b| {
            self.version.encode(b, f);
            self.snap_purged_thru.encode(b, f);
            self.fragstat.encode(b, f);
            self.accounted_fragstat.encode(b, f);
            self.rstat.encode(b, f);
            self.accounted_rstat.encode(b, f);
            self.damage_flags.encode(b, f);
            for (version, stamp) in [&self.recursive_scrub, &self.localized_scrub] {
                version.encode(b, f);
                stamp.encode(b, f);
            }
        });
    }
}
