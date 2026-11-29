//! The CephFS on-disk metadata format, as the C++ MDS reads and writes it.
//!
//! The Rust MDS replaces the C++ MDS on existing file systems without a
//! conversion (decision 2026-11-29). This crate holds the codecs of directory
//! objects and the journal, and a read-only loader. The tables and every write
//! path are not done (`current/ceph-ondisk-compat.md`).
//!
//! References are to the C++ sources in `src/`.

pub mod dentry;
pub mod inode;
pub mod journal;
pub mod load;
pub mod snap;
mod wire;

pub use dentry::{Dentry, DentryValue, Fnode, parse_key};
pub use inode::{Inode, InodeStore, OldInode, decode_inode_object};
