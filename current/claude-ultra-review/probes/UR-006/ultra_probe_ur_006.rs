//! UR-006 probe. The production checkpoint preflight charges 4,096 bytes per
//! inode (`record.rs` `encode_checkpoint_bounded_version`). A real engine
//! namespace of 16,500 file inodes encodes to about 6 MB, about 10 % of the
//! default 64 MiB checkpoint bound. `record.rs` documents that the preflight
//! "may reject a record near the byte limit". These tests assert that
//! contract against the default `Limits` and the production entry point.

use std::collections::BTreeSet;
use std::future::Future;
use std::pin::pin;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll, Waker};

use engine::consts::{CEPH_INO_ROOT, CEPH_O_CREAT, CEPH_O_WRONLY, S_IFMT, S_IFREG};
use engine::durability::EngineCheckpoint;
use engine::journal::MemJournal;
use engine::types::{FilePath, XattrMap};
use engine::{Engine, EngineConfig, Op, Request};
use store::record::{decode_checkpoint, encode_checkpoint, encode_checkpoint_bounded};
use store::{Limits, OwnerToken, StableStore, StoreError, StoreIdentity, framing};

const FILES: usize = 16_500;
const CLIENT: u64 = 45;

/// The bound that `StableStore::write_checkpoint` passes (stable.rs:475-481).
fn production_limit() -> usize {
    Limits::default().max_checkpoint_bytes - framing::OVERHEAD
}

fn is_file(mode: u32) -> bool {
    mode & S_IFMT == S_IFREG
}

/// One flat directory of 16,500 regular files with 8-byte names, created by
/// one client through the real engine. The client reports `oldest_client_tid`
/// equal to the current tid, as a client with serial requests does.
fn namespace() -> &'static (EngineConfig, EngineCheckpoint) {
    static STATE: OnceLock<(EngineConfig, EngineCheckpoint)> = OnceLock::new();
    STATE.get_or_init(|| {
        let config = EngineConfig::default();
        let mut e = Engine::new(config.clone(), MemJournal::new());
        e.open_session(CLIENT);
        for i in 0..FILES {
            let tid = i as u64 + 1;
            let mut request = Request::new(
                tid,
                Op::Create {
                    path: FilePath::child(CEPH_INO_ROOT, format!("f{i:07}")),
                    flags: CEPH_O_CREAT | CEPH_O_WRONLY,
                    mode: 0o644,
                    layout: Default::default(),
                    xattrs: XattrMap::new(),
                    ino: 0,
                },
            );
            request.oldest_client_tid = tid;
            let effects = e.handle_request(CLIENT, request);
            assert!(
                effects
                    .iter()
                    .any(|f| matches!(f, engine::Effect::Reply(r) if r.result == 0)),
                "create {i} failed: {effects:?}"
            );
        }
        let checkpoint = e.checkpoint().expect("quiescent engine checkpoint");
        (config, checkpoint)
    })
}

/// The same checkpoint with only the first `files` regular-file inodes and
/// the dentries that name them. Only the encoder reads it.
fn with_files(cp: &EngineCheckpoint, files: usize) -> EngineCheckpoint {
    let mut out = cp.clone();
    let mut kept = BTreeSet::new();
    let mut dropped = BTreeSet::new();
    out.inodes.retain(|i| {
        if !is_file(i.core.mode) {
            true
        } else if kept.len() < files {
            kept.insert(i.core.ino);
            true
        } else {
            dropped.insert(i.core.ino);
            false
        }
    });
    for inode in &mut out.inodes {
        inode.entries.retain(|(_, d)| !dropped.contains(&d.ino));
    }
    out
}

fn pct(n: usize, of: usize) -> f64 {
    n as f64 * 100.0 / of as f64
}

#[test]
fn ur006_16500_file_checkpoint_fits_default_limit() {
    let (config, cp) = namespace();
    let files = cp.inodes.iter().filter(|i| is_file(i.core.mode)).count();
    assert_eq!(files, FILES);
    let encoded = encode_checkpoint(cp);
    // Precondition: the unbounded encoding is a valid checkpoint that restores.
    let decoded = decode_checkpoint(&encoded).expect("decode the real encoding");
    assert!(decoded == *cp, "decode(encode(checkpoint)) differs");
    Engine::restore(
        config.clone(),
        MemJournal::at_seq(cp.covered_seq, false),
        decoded,
    )
    .expect("restore the real encoding");
    let limit = production_limit();
    let file = cp.inodes.iter().find(|i| is_file(i.core.mode)).unwrap();
    eprintln!(
        "UR-006: one file inode: client_ranges={} old_layouts={} xattrs={} pool_ns={} parent_name={} entries={} remote_links={}",
        file.core.client_ranges.len(),
        file.core.old_layouts.len(),
        file.core.xattrs.len(),
        file.core.layout.pool_ns.len(),
        file.parent.as_ref().map_or(0, |(_, n)| n.len()),
        file.entries.len(),
        file.remote_links.len()
    );
    eprintln!(
        "UR-006: sessions={} completed_requests={} jobs={} free_ranges={} delegated={}",
        cp.sessions.len(),
        cp.sessions.iter().map(|s| s.completed_requests.len()).sum::<usize>(),
        cp.jobs.len(),
        cp.ino_alloc.free.len(),
        cp.ino_alloc.delegated.len()
    );
    eprintln!(
        "UR-006: inodes={} (files={files}), real encoding={} bytes = {:.1} bytes/inode = {:.2} % of limit {limit}",
        cp.inodes.len(),
        encoded.len(),
        encoded.len() as f64 / cp.inodes.len() as f64,
        pct(encoded.len(), limit),
    );
    assert!(
        encoded.len() * 8 < limit,
        "precondition: real encoding is below 1/8 of the limit"
    );
    let bounded = encode_checkpoint_bounded(cp, limit);
    eprintln!(
        "UR-006: encode_checkpoint_bounded(limit={limit}) -> {:?}",
        bounded.as_ref().map(|b| b.len())
    );
    assert_eq!(
        bounded.as_ref().map(|b| b.len()),
        Ok(encoded.len()),
        "DEFECT: the production preflight rejects a {}-byte checkpoint ({:.2} % of the {limit}-byte bound) for {} inodes",
        encoded.len(),
        pct(encoded.len(), limit),
        cp.inodes.len()
    );
    assert!(bounded.unwrap() == encoded);
}

/// A backend that counts operations and fails each one with `Io`.
struct CountingBackend(Arc<AtomicUsize>);

impl store::Backend for CountingBackend {
    fn operate(
        &self,
        _object: &str,
        _operation: osdc::ObjectOperation,
    ) -> impl Future<Output = Result<osdc::OpReply, StoreError>> + Send {
        self.0.fetch_add(1, Ordering::SeqCst);
        std::future::ready(Err(StoreError::Io))
    }
}

impl store::PoolListing for CountingBackend {
    type Cursor = ();
    fn list_pool_page(
        &self,
        _cursor: Option<()>,
        _max_entries: u32,
        _max_bytes: usize,
    ) -> impl Future<Output = Result<store::PoolPage<()>, osdc::PoolListError>> + Send {
        self.0.fetch_add(1, Ordering::SeqCst);
        std::future::ready(Err(osdc::PoolListError::Unsupported))
    }
}

/// The stub backend futures are always ready; one poll completes them.
fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    match future.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(output) => output,
        Poll::Pending => panic!("stub backend futures are always ready"),
    }
}

#[test]
fn ur006_write_checkpoint_with_default_limits_reaches_backend() {
    let (_, cp) = namespace();
    let ops = Arc::new(AtomicUsize::new(0));
    let store = StableStore::new(
        CountingBackend(ops.clone()),
        StoreIdentity {
            cluster_fsid: [7; 16],
            filesystem_id: 1,
            metadata_pool: 1,
        },
        Limits::default(),
    )
    .expect("default limits are valid");
    let owner = OwnerToken {
        shard_epoch: 1,
        rank: 0,
        incarnation: 1,
        gid: 4242,
    };
    let result = block_on(store.write_checkpoint(owner, 1, cp));
    let issued = ops.load(Ordering::SeqCst);
    eprintln!(
        "UR-006: StableStore::write_checkpoint(Limits::default()) -> {:?}; backend operations issued: {issued}",
        result.as_ref().map(|d| d.generation)
    );
    assert!(
        result != Err(StoreError::Capacity) && issued > 0,
        "DEFECT: write_checkpoint returns Capacity before any backend operation for {} inodes ({} encoded bytes)",
        cp.inodes.len(),
        encode_checkpoint(cp).len()
    );
}

#[test]
fn ur006_preflight_rejects_only_near_the_limit() {
    let (_, cp) = namespace();
    let limit = production_limit();
    let accepts = |files: usize| encode_checkpoint_bounded(&with_files(cp, files), limit).is_ok();
    if accepts(FILES) {
        eprintln!("UR-006: no rejection up to {FILES} files");
        return;
    }
    // The preflight charge grows with the file count, so the predicate is monotonic.
    let (mut lo, mut hi) = (0, FILES);
    while hi - lo > 1 {
        let mid = (lo + hi) / 2;
        if accepts(mid) {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    let accepted = encode_checkpoint(&with_files(cp, lo)).len();
    let rejected_state = with_files(cp, hi);
    let rejected = encode_checkpoint(&rejected_state).len();
    eprintln!(
        "UR-006: largest accepted: {lo} files, {} inodes, real encoding {accepted} bytes = {:.2} % of limit",
        lo + cp.inodes.len() - FILES,
        pct(accepted, limit)
    );
    eprintln!(
        "UR-006: first rejected: {hi} files, {} inodes, real encoding {rejected} bytes = {:.2} % of limit {limit}; bounded -> {:?}",
        rejected_state.inodes.len(),
        pct(rejected, limit),
        encode_checkpoint_bounded(&rejected_state, limit).map(|b| b.len())
    );
    assert!(
        rejected * 2 >= limit,
        "DEFECT: the preflight rejects at {hi} files, but the real encoding is {rejected} bytes, {:.2} % of the {limit}-byte bound",
        pct(rejected, limit)
    );
}

/// Control, expected to pass at HEAD: when the bound exceeds the preflight
/// charge (16,501 x about 4,320 bytes = about 71.3 MB), the bounded encoder
/// returns exactly the unbounded bytes. The preflight is the only cause.
#[test]
fn ur006_control_bounded_encoder_matches_when_preflight_fits() {
    let (_, cp) = namespace();
    let encoded = encode_checkpoint(cp);
    let bounded = encode_checkpoint_bounded(cp, 80 << 20).expect("80 MiB bound");
    eprintln!(
        "UR-006 control: encode_checkpoint_bounded(80 MiB) -> Ok({} bytes), equal to unbounded = {}",
        bounded.len(),
        bounded == encoded
    );
    assert!(bounded == encoded);
}
