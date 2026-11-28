//! Directory-object store I/O for shard 0 (`design/dirstore.md`).
//!
//! The published checkpoint descriptor names the objects instead of a full
//! image. Its `covered_seq` is the expiry point `E`. Publication, owner
//! guards and WAL trim are the descriptor paths of [`StableStore`]. Object
//! writes carry no per-object owner guard yet: a fenced owner is
//! blocklisted before a new owner starts (design section 6.2, review item).

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;
use std::task::Poll;

use bytes::Bytes;
use engine::durability::EngineCheckpoint;
use engine::types::Ino;
use osdc::ObjectOperation;

use super::{CheckpointDescriptor, OpenedShard, StableStore, StoreError};
use crate::backend::Backend;
use crate::dirimage::{self, Delta, Fold, Object, ObjectSet};
use crate::dirobj::{self, SEQ_XATTR};

/// Omap keys read per page.
const READ_PAGE: u64 = 1024;
/// Omap keys written or removed per object operation.
const WRITE_KEYS: usize = 512;
/// Object operations in flight at once.
const PARALLEL: usize = 64;

impl CheckpointDescriptor {
    /// A descriptor that names the directory objects of shard 0.
    pub fn objects(generation: u64, covered_seq: u64) -> Self {
        CheckpointDescriptor {
            generation,
            covered_seq,
            manifest_name: dirobj::meta_object(0),
            manifest_checksum: 0,
        }
    }

    /// Whether this descriptor names directory objects, not a full image.
    pub fn is_objects(&self) -> bool {
        self.manifest_name == dirobj::meta_object(0)
    }
}

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Run futures with at most [`PARALLEL`] in flight. Returns the first error
/// after every started future has finished.
async fn run_bounded<'a>(
    mut todo: Vec<BoxFuture<'a, Result<(), StoreError>>>,
) -> Result<(), StoreError> {
    todo.reverse();
    let mut running: Vec<BoxFuture<'a, Result<(), StoreError>>> = Vec::new();
    let mut first_error = None;
    loop {
        while running.len() < PARALLEL
            && first_error.is_none()
            && let Some(f) = todo.pop()
        {
            running.push(f);
        }
        if running.is_empty() {
            return first_error.map_or(Ok(()), Err);
        }
        let result = std::future::poll_fn(|cx| {
            for i in 0..running.len() {
                if let Poll::Ready(r) = running[i].as_mut().poll(cx) {
                    drop(running.swap_remove(i));
                    return Poll::Ready(r);
                }
            }
            Poll::Pending
        })
        .await;
        if let Err(e) = result
            && first_error.is_none()
        {
            first_error = Some(e);
        }
    }
}

impl<B: Backend + Sync + Send> StableStore<B> {
    /// Write every object a delta changes. Each object gets the delta's
    /// `seq`. Large key sets take several operations per object; a crash
    /// between them is completed by the startup fold.
    pub async fn write_delta(&self, delta: &Delta) -> Result<(), StoreError> {
        let mut ops: Vec<(String, ObjectOperation)> = Vec::new();
        for name in &delta.deleted {
            let mut op = ObjectOperation::new();
            op.remove();
            ops.push((name.clone(), op));
        }
        let names: BTreeSet<&String> = delta.puts.keys().chain(delta.removes.keys()).collect();
        for name in names {
            let removes: Vec<Bytes> = delta
                .removes
                .get(name)
                .into_iter()
                .flatten()
                .map(|k| Bytes::copy_from_slice(k))
                .collect();
            let puts: Vec<(Bytes, Bytes)> = delta
                .puts
                .get(name)
                .into_iter()
                .flatten()
                .map(|(k, v)| (Bytes::copy_from_slice(k), v.clone()))
                .collect();
            let mut first = true;
            let mut chunks_r = removes.chunks(WRITE_KEYS);
            let mut chunks_p = puts.chunks(WRITE_KEYS);
            loop {
                let r = chunks_r.next();
                let p = chunks_p.next();
                if r.is_none() && p.is_none() && !first {
                    break;
                }
                let mut op = ObjectOperation::new();
                if first {
                    // Removing keys of a missing object must not fail.
                    op.create(false);
                }
                if let Some(keys) = r {
                    op.omap_rm_keys(&keys.iter().cloned().collect());
                }
                if let Some(values) = p {
                    op.omap_set_vals(&values.iter().cloned().collect::<BTreeMap<_, _>>());
                }
                op.setxattr(SEQ_XATTR, dirobj::encode_seq(delta.seq));
                ops.push((name.clone(), op));
                first = false;
            }
        }
        let futures = ops
            .into_iter()
            .map(|(name, op)| {
                Box::pin(async move {
                    let deleting = delta.deleted.contains(&name);
                    match self.operate(&name, op).await {
                        Ok(_) => Ok(()),
                        // A missing object is already deleted.
                        Err(StoreError::MissingState) if deleting => Ok(()),
                        Err(e) => Err(e),
                    }
                }) as BoxFuture<'_, _>
            })
            .collect();
        run_bounded(futures).await
    }

    /// Write a whole object set, as conversion does.
    pub async fn write_image(&self, set: &ObjectSet, seq: u64) -> Result<(), StoreError> {
        let mut delta = Delta {
            seq,
            ..Delta::default()
        };
        for (name, object) in set {
            delta.puts.insert(name.clone(), object.omap.clone());
        }
        self.write_delta(&delta).await
    }

    /// Read one object's omap and `seq`. A missing object is `None`.
    async fn read_dir_object(&self, name: &str) -> Result<Option<Object>, StoreError> {
        let mut object = Object::default();
        let mut after: Vec<u8> = Vec::new();
        loop {
            let mut op = ObjectOperation::new();
            op.omap_get_vals(&after, b"", READ_PAGE);
            let reply = match self.operate(name, op).await {
                Ok(r) => r,
                Err(StoreError::MissingState) => return Ok(None),
                Err(e) => return Err(e),
            };
            let (values, more) = osdc::ops::decode_omap_vals(&reply.out(0), READ_PAGE)
                .map_err(|_| StoreError::Corrupt)?;
            let Some(last) = values.keys().next_back().cloned() else {
                break;
            };
            for (k, v) in values {
                object.omap.insert(k.to_vec(), v);
            }
            if !more {
                break;
            }
            after = last.to_vec();
        }
        Ok(Some(object))
    }

    async fn read_into(
        &self,
        set: &mut ObjectSet,
        names: &BTreeSet<String>,
    ) -> Result<(), StoreError> {
        let names: Vec<&String> = names.iter().filter(|n| !set.contains_key(*n)).collect();
        let found = std::sync::Mutex::new(Vec::new());
        let futures = names
            .into_iter()
            .map(|name| {
                let found = &found;
                Box::pin(async move {
                    if let Some(object) = self.read_dir_object(name).await? {
                        found
                            .lock()
                            .map_err(|_| StoreError::Io)?
                            .push((name.clone(), object));
                    }
                    Ok(())
                }) as BoxFuture<'_, _>
            })
            .collect();
        run_bounded(futures).await?;
        for (name, object) in found.into_inner().map_err(|_| StoreError::Io)? {
            set.insert(name, object);
        }
        Ok(())
    }

    /// Startup from directory objects (design section 5). Reads the small
    /// tables, every directory reachable from the root and every directory
    /// the WAL tail touches, folds the tail into them again, and decodes the
    /// state at the tail. The returned fold holds the tail's changes as its
    /// pending delta, so the next flush completes any flush a crash cut short.
    pub async fn load_objects(
        &self,
        opened: &OpenedShard,
        max_value: usize,
    ) -> Result<(EngineCheckpoint, Fold), StoreError> {
        self.no_pending()?;
        let descriptor = opened.checkpoint.as_ref().ok_or(StoreError::MissingState)?;
        if !descriptor.is_objects() {
            return Err(StoreError::WrongFormat);
        }
        let mut records = Vec::new();
        for (seq, bytes) in self.load_tail(&opened.frozen).await? {
            let record =
                crate::record::decode_record(&bytes).map_err(crate::record::store_decode_error)?;
            records.push((seq, record));
        }
        let shard = 0;
        let mut set = ObjectSet::new();
        let tables: BTreeSet<String> = [
            dirobj::meta_object(shard),
            dirobj::root_object(shard),
            dirobj::stray_object(shard),
            dirobj::retry_object(shard),
            dirobj::cleanup_object(shard),
            dirobj::jobs_object(shard),
        ]
        .into();
        self.read_into(&mut set, &tables).await?;
        // The descriptor is the authoritative expiry point.
        dirimage::advance_expiry(&mut set, shard, descriptor.covered_seq);
        let touched = dirimage::touched_dirs(&records);
        self.load_closure(&mut set, touched).await?;
        let mut fold = Fold::from_objects(&set, shard, max_value)?;
        for (seq, record) in &records {
            if *seq <= fold.last_seq() {
                continue;
            }
            fold.fold(*seq, record).map_err(|e| match e {
                dirimage::FoldError::Store(e) => e,
                _ => StoreError::Corrupt,
            })?;
        }
        fold.pending().apply(&mut set);
        dirimage::advance_expiry(&mut set, shard, fold.last_seq());
        // Directories that became reachable through the tail.
        self.load_closure(&mut set, BTreeSet::new()).await?;
        let checkpoint = dirimage::decode_image(&set, shard)?;
        Ok((checkpoint, fold))
    }

    /// Read `extra` and then every directory object of a directory inode
    /// the set mentions, until no new one appears.
    async fn load_closure(
        &self,
        set: &mut ObjectSet,
        extra: BTreeSet<Ino>,
    ) -> Result<(), StoreError> {
        let mut wanted: BTreeSet<String> =
            extra.iter().map(|ino| dirobj::dir_object(*ino)).collect();
        wanted.insert(dirobj::dir_object(engine::consts::CEPH_INO_ROOT));
        let mut seen: BTreeSet<String> = BTreeSet::new();
        loop {
            wanted.retain(|n| !seen.contains(n));
            if wanted.is_empty() {
                return Ok(());
            }
            self.read_into(set, &wanted).await?;
            seen.extend(wanted.iter().cloned());
            wanted = dirimage::dir_inodes(set)?
                .into_iter()
                .map(dirobj::dir_object)
                .collect();
        }
    }
}
