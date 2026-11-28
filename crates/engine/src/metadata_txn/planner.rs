//! Map [`crate::request::Op`] to [`crate::concurrent::MetadataTxn`] plans.

use crate::Ino;
use crate::concurrent::{
    LockMode, LockRequest, LockResource, MetadataDelta, MetadataTxn, ObjectRef, ReadDependency,
    STREAM_NAMESPACE, Scheduler, TxnId, WriteIntent,
};
use crate::request::Op;
use crate::types::FilePath;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanError {
    Unsupported(&'static str),
    InvalidPath(&'static str),
    DepthZeroMutate,
}

/// Versions for read-set validation. Phase 1 uses caller-supplied dir versions.
pub struct PlanContext {
    pub txn_id: TxnId,
    dir_version: Box<dyn Fn(Ino) -> u64>,
}

impl PlanContext {
    pub fn new(txn_id: TxnId, dir_version: impl Fn(Ino) -> u64 + 'static) -> Self {
        Self {
            txn_id,
            dir_version: Box::new(dir_version),
        }
    }

    fn dir_version(&self, ino: Ino) -> u64 {
        (self.dir_version)(ino)
    }
}

pub struct ClientOpPlanner;

impl ClientOpPlanner {
    /// Wire-format tid is the metadata transaction id on the production path (phase 2).
    pub fn plan_request(ctx: &PlanContext, req: &crate::Request) -> Result<MetadataTxn, PlanError> {
        Self::plan(ctx, &req.op)
    }

    pub fn plan(ctx: &PlanContext, op: &Op) -> Result<MetadataTxn, PlanError> {
        match op {
            Op::Create { path, ino, .. }
            | Op::Mkdir { path, ino, .. }
            | Op::Mknod { path, ino, .. }
            | Op::Symlink { path, ino, .. } => Self::plan_name_create(ctx, path, *ino),
            Op::Link { path, .. } => Self::plan_link(ctx, path),
            Op::Unlink { path } | Op::Rmdir { path } => Self::plan_unlink(ctx, path),
            Op::Rename { dst, src } => Self::plan_rename(ctx, dst, src),
            Op::Setattr { path, .. } | Op::Setxattr { path, .. } | Op::Rmxattr { path, .. } => {
                Self::plan_inode_exclusive(ctx, path)
            }
            Op::Open { path, .. } => Self::plan_open(ctx, path),
            Op::Lookup { path, .. }
            | Op::Getattr { path, .. }
            | Op::Getvxattr { path, .. }
            | Op::Readdir { path, .. }
            | Op::LookupSnap { path, .. }
            | Op::Lssnap { path, .. } => Self::plan_read(ctx, path),
            Op::LookupIno { ino, .. } | Op::LookupParent { ino } | Op::LookupName { ino, .. } => {
                Ok(Self::plan_read_ino(ctx, *ino))
            }
            Op::SetFileLock { path, .. } | Op::GetFileLock { path, .. } => {
                Self::plan_inode_shared(ctx, path)
            }
            Op::Mksnap { .. } => Err(PlanError::Unsupported("mksnap")),
            Op::Other { .. } => Err(PlanError::Unsupported("other")),
        }
    }

    fn parent_name(path: &FilePath) -> Result<(Ino, Vec<u8>), PlanError> {
        let name = path.last().ok_or(PlanError::DepthZeroMutate)?.to_vec();
        Ok((path.ino, name))
    }

    fn target_ino(path: &FilePath) -> Result<Ino, PlanError> {
        if path.depth() == 0 {
            Ok(path.ino)
        } else {
            Err(PlanError::InvalidPath("need inode depth 0"))
        }
    }

    fn plan_name_create(
        ctx: &PlanContext,
        path: &FilePath,
        ino: Ino,
    ) -> Result<MetadataTxn, PlanError> {
        let (dir, name) = Self::parent_name(path)?;
        Ok(Scheduler::new().plan_create(ctx.txn_id, dir, &name, ino))
    }

    fn plan_unlink(ctx: &PlanContext, path: &FilePath) -> Result<MetadataTxn, PlanError> {
        let (dir, name) = Self::parent_name(path)?;
        Ok(Scheduler::new().plan_unlink(ctx.txn_id, dir, &name))
    }

    fn plan_link(ctx: &PlanContext, path: &FilePath) -> Result<MetadataTxn, PlanError> {
        let (dir, name) = Self::parent_name(path)?;
        let version = ctx.dir_version(dir);
        Ok(MetadataTxn {
            id: ctx.txn_id,
            participants: vec![0],
            read_set: vec![ReadDependency {
                object: ObjectRef::Dir(dir),
                version,
            }],
            write_set: vec![WriteIntent::Exclusive(ObjectRef::Name {
                dir,
                name: name.clone(),
            })],
            locks: vec![
                LockRequest {
                    resource: LockResource::Shard,
                    mode: LockMode::Ix,
                },
                LockRequest {
                    resource: LockResource::Dir(dir),
                    mode: LockMode::Ix,
                },
                LockRequest {
                    resource: LockResource::Dentry {
                        dir,
                        name: name.clone(),
                    },
                    mode: LockMode::X,
                },
            ],
            mutations: vec![MetadataDelta::PutName { dir, name, ino: 0 }],
            dependencies: Vec::new(),
            stream: STREAM_NAMESPACE,
        })
    }

    fn plan_rename(
        ctx: &PlanContext,
        dst: &FilePath,
        src: &FilePath,
    ) -> Result<MetadataTxn, PlanError> {
        let (dir_s, name_s) = Self::parent_name(src)?;
        let (dir_d, name_d) = Self::parent_name(dst)?;
        let version_s = ctx.dir_version(dir_s);
        let version_d = ctx.dir_version(dir_d);
        Ok(MetadataTxn {
            id: ctx.txn_id,
            participants: vec![0],
            read_set: vec![
                ReadDependency {
                    object: ObjectRef::Dir(dir_s),
                    version: version_s,
                },
                ReadDependency {
                    object: ObjectRef::Name {
                        dir: dir_s,
                        name: name_s.clone(),
                    },
                    version: version_s,
                },
                ReadDependency {
                    object: ObjectRef::Dir(dir_d),
                    version: version_d,
                },
            ],
            write_set: vec![
                WriteIntent::Exclusive(ObjectRef::Name {
                    dir: dir_s,
                    name: name_s.clone(),
                }),
                WriteIntent::Exclusive(ObjectRef::Name {
                    dir: dir_d,
                    name: name_d.clone(),
                }),
            ],
            locks: {
                // Coarse-to-fine, then inode/name order. Source-then-dest
                // order fails validation when the source directory inode is
                // greater, and a failed plan parked the rename forever.
                let mut locks = vec![
                    LockRequest {
                        resource: LockResource::Shard,
                        mode: LockMode::Ix,
                    },
                    LockRequest {
                        resource: LockResource::Dir(dir_s),
                        mode: LockMode::Ix,
                    },
                    LockRequest {
                        resource: LockResource::Dir(dir_d),
                        mode: LockMode::Ix,
                    },
                    LockRequest {
                        resource: LockResource::Dentry {
                            dir: dir_s,
                            name: name_s,
                        },
                        mode: LockMode::X,
                    },
                    LockRequest {
                        resource: LockResource::Dentry {
                            dir: dir_d,
                            name: name_d,
                        },
                        mode: LockMode::X,
                    },
                ];
                locks.sort_by(|a, b| a.resource.cmp(&b.resource));
                locks.dedup_by(|a, b| a.resource == b.resource);
                locks
            },
            mutations: Vec::new(),
            dependencies: Vec::new(),
            stream: STREAM_NAMESPACE,
        })
    }

    fn plan_inode_exclusive(ctx: &PlanContext, path: &FilePath) -> Result<MetadataTxn, PlanError> {
        let ino = Self::target_ino(path)?;
        Ok(MetadataTxn {
            id: ctx.txn_id,
            participants: vec![0],
            read_set: vec![ReadDependency {
                object: ObjectRef::Dir(ino),
                version: ctx.dir_version(ino),
            }],
            write_set: vec![WriteIntent::Exclusive(ObjectRef::Dir(ino))],
            locks: vec![
                LockRequest {
                    resource: LockResource::Shard,
                    mode: LockMode::Ix,
                },
                LockRequest {
                    resource: LockResource::Field { ino },
                    mode: LockMode::X,
                },
            ],
            mutations: Vec::new(),
            dependencies: Vec::new(),
            stream: STREAM_NAMESPACE,
        })
    }

    fn plan_inode_shared(ctx: &PlanContext, path: &FilePath) -> Result<MetadataTxn, PlanError> {
        let ino = Self::target_ino(path)?;
        Ok(Self::plan_read_ino(ctx, ino))
    }

    fn plan_open(ctx: &PlanContext, path: &FilePath) -> Result<MetadataTxn, PlanError> {
        if path.depth() == 0 {
            Ok(Self::plan_read_ino(ctx, path.ino))
        } else {
            Self::plan_read(ctx, path)
        }
    }

    fn plan_read(ctx: &PlanContext, path: &FilePath) -> Result<MetadataTxn, PlanError> {
        let ino = if path.depth() == 0 {
            path.ino
        } else {
            path.ino
        };
        let version = ctx.dir_version(ino);
        Ok(MetadataTxn {
            id: ctx.txn_id,
            participants: vec![0],
            read_set: vec![ReadDependency {
                object: ObjectRef::Dir(ino),
                version,
            }],
            write_set: Vec::new(),
            locks: vec![
                LockRequest {
                    resource: LockResource::Shard,
                    mode: LockMode::Is,
                },
                LockRequest {
                    resource: LockResource::Dir(ino),
                    mode: LockMode::S,
                },
            ],
            mutations: Vec::new(),
            dependencies: Vec::new(),
            stream: STREAM_NAMESPACE,
        })
    }

    fn plan_read_ino(ctx: &PlanContext, ino: Ino) -> MetadataTxn {
        MetadataTxn {
            id: ctx.txn_id,
            participants: vec![0],
            read_set: Vec::new(),
            write_set: Vec::new(),
            locks: vec![
                LockRequest {
                    resource: LockResource::Shard,
                    mode: LockMode::Is,
                },
                LockRequest {
                    resource: LockResource::Field { ino },
                    mode: LockMode::S,
                },
            ],
            mutations: Vec::new(),
            dependencies: Vec::new(),
            stream: STREAM_NAMESPACE,
        }
    }
}
