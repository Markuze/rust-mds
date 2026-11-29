//! UR-010 probe (review evidence, not production code).
//!
//! Default engine configuration (`writeable_range_max_inc_objs` = 1,024) and
//! the default 4 MiB layout. Client 42 asks for `max_size` = 13 GiB, as a
//! client does before it writes up to offset 13 GiB. The MDS grants
//! 13 GiB + 1,024 x 4 MiB = 17 GiB (4,352 objects). The writer host then
//! dies: eviction fences it and kills the session. The kill keeps the range
//! and commits a RecoverSize job with `max_size` = 17 GiB. The P0
//! 4,096-object data-work cap (`rados.rs` `lifecycle_budget`) refuses every
//! attempt with E2BIG.
//!
//! The tests assert the correct behaviour: the job completes, an unrelated
//! client is served, and a restarted rank finishes recovery. The `control`
//! tests run the same harness with a 1 GiB writer (range below the cap).

use super::*;
use crate::{
    test_backend::{Fence, MemoryBackend, data::DataIo},
    test_runtime::{Peer, Worker, create, send},
};
use engine::{EngineConfig, LifecycleIntent, LifecycleKind, LifecycleResult};
use proto::{MClientRequest, MClientSession, MdsOp, SessionOp};

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;
const OBJECT: u64 = 4 * MIB;
const ATTEMPTS: usize = 8;

// Copies of the private helpers in daemon/tests/faults.rs.
fn install(d: &mut Daemon, server: Server, worker: &Worker) {
    let owner = server.owner();
    let membership = Membership {
        rank: 0,
        incarnation: owner.incarnation as i32,
        gid: owner.gid,
    };
    d.test_global_id = Some(owner.gid);
    d.membership = Some(membership);
    let map = d.mdsmap.as_mut().unwrap();
    let mut info = map.mds_info.values().next().unwrap().clone();
    info.global_id = owner.gid;
    info.inc = owner.incarnation as i32;
    map.up.insert(0, owner.gid);
    map.mds_info.clear();
    map.mds_info.insert(owner.gid, info);
    d.server = Some(server);
    d.phase = Phase::Loading;
    d.state = MdsState::ACTIVE;
    d.authority = worker.authority.clone();
    d.authority_rx = d.authority.subscribe();
    d.storage_tx = Some(worker.tx.clone());
    d.jobs.clear();
    d.refresh_authority();
}
async fn settle_real(d: &mut Daemon, worker: &mut Worker) {
    for _ in 0..4096 {
        d.refresh_authority();
        let server = d.server.as_mut().unwrap();
        server.pump(&mut d.sessions, 32);
        if server.pending_storage() > 0 {
            d.on_storage_event(worker.event().await).unwrap();
        } else if !server.has_work() {
            d.drive_phase().unwrap();
            return;
        }
    }
    panic!("actual daemon worker did not settle");
}
async fn next_job(rx: &mut mpsc::Receiver<ControlEvent>) -> ControlEvent {
    tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await
        .unwrap()
        .unwrap()
}

fn replies(peer: &Peer, tid: u64) -> Vec<proto::MClientReply> {
    peer.output
        .lock()
        .unwrap()
        .iter()
        .filter(|raw| raw.msg_type == proto::msg_type::CLIENT_REPLY)
        .map(|raw| proto::MClientReply::from_raw(raw.clone()).unwrap())
        .filter(|reply| reply.tid == tid)
        .collect()
}

/// `Locker::calc_new_max_size` at the default layout and increment.
fn granted(max_size: u64) -> u64 {
    ((max_size + 1) << 1)
        .min(max_size + 1024 * OBJECT)
        .div_ceil(OBJECT)
        * OBJECT
}

struct LostWriter {
    backend: MemoryBackend,
    worker: Worker,
    server: Server,
    sessions: SessionMap,
    job: LifecycleIntent,
    other: Peer,
    other_dir: u64,
}

/// Client 43 is healthy and owns directory /other. Client 42 creates /file,
/// asks for `max_size` = `written`, leaves data objects up to `written`, and
/// is evicted (session kill) before it flushes the size.
async fn lost_writer(data: &DataIo, pool: i64, written: u64) -> LostWriter {
    let backend = MemoryBackend::default();
    let config = EngineConfig {
        data_pools: vec![pool],
        ..Default::default()
    };
    assert_eq!(config.writeable_range_max_inc_objs, 1024, "daemon default");
    let (loaded, mut worker) = Worker::load(backend.clone(), 1, true, config).await;
    let mut server = worker.server(loaded);
    let mut sessions = SessionMap::default();
    worker.ready(&mut server, &mut sessions).await;

    let other = Peer::new(43);
    send(
        &mut server,
        &mut sessions,
        43,
        &other,
        MClientSession::new(SessionOp::REQUEST_OPEN, 0),
    );
    worker.settle(&mut server, &mut sessions).await;
    let mut mkdir = MClientRequest::new(1, MdsOp::MKDIR);
    mkdir.path = proto::FilePath::new(1, "other");
    mkdir.head.flags = proto::request::request_flags::WANT_DENTRY;
    mkdir.head.args = proto::request::MknodArgs {
        mode: 0o755,
        rdev: 0,
    }
    .to_args();
    send(&mut server, &mut sessions, 43, &other, mkdir);
    worker.settle(&mut server, &mut sessions).await;
    let made = replies(&other, 1);
    assert_eq!(made.len(), 1, "setup: MKDIR /other replies");
    assert_eq!(made[0].result, 0);
    let other_dir = made[0].trace.target.as_ref().unwrap().ino;

    let writer = Peer::new(42);
    let file = create(&mut worker, &mut server, &mut sessions, &writer).await;
    assert_eq!(u64::from(file.layout.object_size), OBJECT);
    assert_eq!(file.layout.stripe_count, 1);
    send(
        &mut server,
        &mut sessions,
        42,
        &writer,
        proto::MClientCaps {
            op: proto::CapOp::UPDATE,
            ino: file.ino,
            cap_id: file.cap.cap_id,
            seq: file.cap.seq,
            issue_seq: file.cap.seq,
            caps: file.cap.caps,
            wanted: file.cap.wanted,
            max_size: written,
            ..Default::default()
        },
    );
    worker.settle(&mut server, &mut sessions).await;
    let range = server
        .checkpoint_for_test()
        .unwrap()
        .inodes
        .iter()
        .find(|i| i.core.ino == file.ino)
        .unwrap()
        .core
        .client_ranges
        .get(&42)
        .copied();
    assert_eq!(range, Some(granted(written)), "setup: size + 1,024 objects");

    let (tx, mut rx) = mpsc::channel(4);
    server.set_evict_channel(tx);
    server.request_eviction(&mut sessions, 42);
    let fence = Fence::new(backend.clone());
    let epoch = fencing::fence(&fence, &writer.addr, 0).await.unwrap();
    assert!(server.finish_eviction(&mut sessions, rx.try_recv().unwrap(), epoch));
    worker.settle(&mut server, &mut sessions).await;
    let job = server
        .checkpoint_for_test()
        .unwrap()
        .jobs
        .into_iter()
        .find(|job| matches!(job.kind, LifecycleKind::RecoverSize { .. }))
        .expect("setup: the kill close commits a RecoverSize job");
    let LifecycleKind::RecoverSize {
        layouts, max_size, ..
    } = &job.kind
    else {
        unreachable!();
    };
    assert_eq!(
        *max_size,
        granted(written),
        "setup: job bound = writer range"
    );
    assert_eq!(layouts.len(), 1);
    let os = layouts[0].object_size as usize;
    for (objno, byte, sec) in [(0, 0x61, 30), (written / OBJECT - 1, 0x62, 42)] {
        data.put(
            pool,
            &layouts[0].pool_ns,
            job.ino,
            objno,
            vec![byte; os],
            denc::UTime { sec, nsec: 0 },
        );
    }
    LostWriter {
        backend,
        worker,
        server,
        sessions,
        job,
        other,
        other_dir,
    }
}

#[allow(dead_code)] // Fields are read through the Debug output.
#[derive(Debug)]
struct Outcome {
    written: u64,
    job_max_size: u64,
    job_objects: u64,
    results: Vec<Result<LifecycleResult, String>>,
    osd_ops: usize,
    job_pending: bool,
    failures: Option<u32>,
    next_retry_secs: Option<u64>,
    unrelated_reply_before_first_attempt: Vec<i32>,
    unrelated_reply: Vec<i32>,
    structural_done: bool,
    recovered: bool,
    want_state: MdsState,
    inode_size: Result<u64, String>,
}

/// Run up to `ATTEMPTS` daemon job attempts. The probe skips the daemon
/// backoff (2, 4, ... 64 s) by resetting `retry_at`.
async fn attempts(
    d: &mut Daemon,
    worker: &mut Worker,
    controls: &mut mpsc::Receiver<ControlEvent>,
    job: &LifecycleIntent,
) -> Vec<Result<LifecycleResult, String>> {
    let mut results = Vec::new();
    for _ in 0..ATTEMPTS {
        if !d.server.as_ref().unwrap().has_job(job.id) {
            break;
        }
        if let Some(attempt) = d.jobs.get_mut(&job.id) {
            attempt.retry_at = Instant::now();
        }
        d.drive_jobs();
        let event = next_job(controls).await;
        if let ControlEvent::Job { id, result, .. } = &event {
            assert_eq!(*id, job.id);
            results.push(result.clone());
        }
        d.on_control_event(event);
        settle_real(d, worker).await;
    }
    results
}

fn outcome(
    d: &Daemon,
    data: &DataIo,
    ops_before: usize,
    job: &LifecycleIntent,
    written: u64,
    results: Vec<Result<LifecycleResult, String>>,
) -> Outcome {
    let LifecycleKind::RecoverSize {
        layouts, max_size, ..
    } = &job.kind
    else {
        unreachable!();
    };
    let server = d.server.as_ref().unwrap();
    let attempt = d.jobs.get(&job.id);
    Outcome {
        written,
        job_max_size: *max_size,
        job_objects: crate::rados::num_objects(&layouts[0], *max_size),
        results,
        osd_ops: data.0.lock().unwrap().trace.len() - ops_before,
        job_pending: server.has_job(job.id),
        failures: attempt.map(|a| a.failures),
        next_retry_secs: attempt.map(|a| {
            a.retry_at
                .saturating_duration_since(Instant::now())
                .as_secs_f64()
                .round() as u64
        }),
        unrelated_reply_before_first_attempt: vec![],
        unrelated_reply: vec![],
        structural_done: server.recovery_structural_done(),
        recovered: server.recovered(),
        want_state: d.beacon.want_state(),
        inode_size: server
            .checkpoint_for_test()
            .map(|image| {
                image
                    .inodes
                    .iter()
                    .find(|i| i.core.ino == job.ino)
                    .unwrap()
                    .core
                    .size
            })
            .map_err(|e| e.to_string()),
    }
}

/// Live rank: the job is pending while client 43 sends GETATTR /other.
async fn live_case(written: u64) -> Outcome {
    eprintln!("UR-010 probe build: {}", env!("CARGO_MANIFEST_DIR"));
    let data = DataIo::default();
    let (objecter, pool) = data.objecter().await;
    let LostWriter {
        mut worker,
        server,
        sessions,
        job,
        other,
        other_dir,
        ..
    } = lost_writer(&data, pool, written).await;
    let (mut d, _, mut controls) = offline_daemon().await;
    d.objecter.shutdown();
    d.objecter = objecter;
    install(&mut d, server, &worker);
    d.sessions = sessions;
    d.drive_phase().unwrap();
    d.refresh_authority();
    assert!(d.is_serving(), "setup: the rank serves");
    assert!(d.server.as_ref().unwrap().has_job(job.id));

    let mut getattr = MClientRequest::new(2, MdsOp::GETATTR);
    getattr.path = proto::FilePath::new(other_dir, "");
    send(
        d.server.as_mut().unwrap(),
        &mut d.sessions,
        43,
        &other,
        getattr,
    );
    settle_real(&mut d, &mut worker).await;
    let before: Vec<i32> = replies(&other, 2).iter().map(|r| r.result).collect();

    let ops_before = data.0.lock().unwrap().trace.len();
    let results = attempts(&mut d, &mut worker, &mut controls, &job).await;
    let mut outcome = outcome(&d, &data, ops_before, &job, written, results);
    outcome.unrelated_reply_before_first_attempt = before;
    outcome.unrelated_reply = replies(&other, 2).iter().map(|r| r.result).collect();
    stop_offline(&d);
    worker.stop().await;
    outcome
}

/// Restart: a successor loads the durable job and the dead writer's range,
/// from the WAL tail or (with `checkpoint`) from a checkpoint image.
async fn restart_case(written: u64, checkpoint: bool) -> Outcome {
    eprintln!("UR-010 probe build: {}", env!("CARGO_MANIFEST_DIR"));
    let data = DataIo::default();
    let (objecter, pool) = data.objecter().await;
    let LostWriter {
        backend,
        worker: mut first,
        server: mut old,
        sessions: mut old_sessions,
        job,
        ..
    } = lost_writer(&data, pool, written).await;
    if checkpoint {
        old.request_checkpoint();
        first.settle(&mut old, &mut old_sessions).await;
    }
    let config = first.config.clone();
    first.stop().await;
    let (loaded, mut worker) = Worker::load(backend, 2, false, config).await;
    assert_eq!(
        loaded.state.jobs.contains(&job),
        checkpoint,
        "setup: the checkpoint image holds the job only after a checkpoint"
    );
    let server = worker.server(loaded);
    let restored = server.checkpoint_for_test().unwrap();
    assert!(restored.jobs.contains(&job), "setup: the job is durable");
    let range = restored
        .inodes
        .iter()
        .find(|i| i.core.ino == job.ino)
        .unwrap()
        .core
        .client_ranges
        .get(&42)
        .copied();
    assert_eq!(range, Some(granted(written)), "setup: kill keeps the range");
    let (mut d, _, mut controls) = offline_daemon().await;
    d.objecter.shutdown();
    d.objecter = objecter;
    install(&mut d, server, &worker);
    d.state = MdsState::RECONNECT;
    d.refresh_authority();
    settle_real(&mut d, &mut worker).await;
    let reconnect = Peer::new(53);
    send(
        d.server.as_mut().unwrap(),
        &mut d.sessions,
        43,
        &reconnect,
        proto::MClientReconnect::default(),
    );
    settle_real(&mut d, &mut worker).await;
    assert!(d.server.as_ref().unwrap().recovery_structural_done());
    d.state = MdsState::REJOIN;
    d.refresh_authority();
    d.drive_phase().unwrap();
    assert_eq!(d.beacon.want_state(), MdsState::CLIENTREPLAY);
    d.state = MdsState::CLIENTREPLAY;
    d.refresh_authority();
    assert!(
        d.data_work_allowed(),
        "setup: data work runs in CLIENTREPLAY"
    );

    let ops_before = data.0.lock().unwrap().trace.len();
    let results = attempts(&mut d, &mut worker, &mut controls, &job).await;
    d.drive_phase().unwrap();
    let outcome = outcome(&d, &data, ops_before, &job, written, results);
    stop_offline(&d);
    worker.stop().await;
    outcome
}

fn live_ok(o: &Outcome) -> bool {
    !o.job_pending && o.unrelated_reply == vec![0] && o.inode_size == Ok(o.written)
}
fn restart_ok(o: &Outcome) -> bool {
    !o.job_pending && o.recovered && o.inode_size == Ok(o.written)
}

#[tokio::test]
async fn ur010_control_live_1_gib_writer_job_finishes_and_client_is_served() {
    let o = live_case(GIB).await;
    eprintln!("UR-010 control live outcome: {o:#?}");
    assert!(live_ok(&o), "control failed: {o:#?}");
}

#[tokio::test]
async fn ur010_live_13_gib_writer_job_must_finish_and_unrelated_client_must_be_served() {
    let o = live_case(13 * GIB).await;
    eprintln!("UR-010 live outcome: {o:#?}");
    assert!(
        live_ok(&o),
        "UR-010 live: after {} daemon attempts the RecoverSize job (max_size {} = {} \
         objects) is still pending={}, results={:?}, OSD ops={}; GETATTR /other from \
         client 43 got replies {:?}; inode size {:?} (expected {})",
        o.results.len(),
        o.job_max_size,
        o.job_objects,
        o.job_pending,
        o.results,
        o.osd_ops,
        o.unrelated_reply,
        o.inode_size,
        o.written
    );
}

#[tokio::test]
async fn ur010_control_restart_1_gib_writer_finishes_recovery() {
    let o = restart_case(GIB, false).await;
    eprintln!("UR-010 control restart outcome: {o:#?}");
    assert!(restart_ok(&o), "control failed: {o:#?}");
}

fn assert_restart(o: &Outcome, source: &str) {
    assert!(
        restart_ok(o),
        "UR-010 restart ({source}): after {} daemon attempts in CLIENTREPLAY the \
         required RecoverSize job (max_size {} = {} objects) is still pending={}, \
         results={:?}, OSD ops={}; structural_done={} recovered={} want_state={:?}",
        o.results.len(),
        o.job_max_size,
        o.job_objects,
        o.job_pending,
        o.results,
        o.osd_ops,
        o.structural_done,
        o.recovered,
        o.want_state
    );
}

#[tokio::test]
async fn ur010_restart_13_gib_writer_from_wal_tail_must_finish_recovery() {
    let o = restart_case(13 * GIB, false).await;
    eprintln!("UR-010 restart (WAL tail) outcome: {o:#?}");
    assert_restart(&o, "WAL tail");
}

#[tokio::test]
async fn ur010_restart_13_gib_writer_from_checkpoint_must_finish_recovery() {
    let o = restart_case(13 * GIB, true).await;
    eprintln!("UR-010 restart (checkpoint) outcome: {o:#?}");
    assert_restart(&o, "checkpoint");
}
