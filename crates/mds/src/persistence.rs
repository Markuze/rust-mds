//! Native root-shard bootstrap, separate authority acquisition and serialized store worker.
//! Storage awaits run here, never in the daemon event dispatcher.

use denc::{Bytes, Decode};
use engine::{
    Engine, EngineCheckpoint, EngineConfig, InoRange, JournalRecord, RecoverySemantics, SessionKey,
};
use monc::{MdsMap, MdsState};
use std::{sync::Arc, time::Duration};
use store::{
    AcquiredSessions, Backend, BootstrapPlan, BootstrapStore, CheckpointDescriptor, FencedWriter,
    FormatPhase, Limits, NewSessionRecord, OwnerToken, PoolListing, RankOwner, RankSessionState,
    SessionLifecycle, SessionRecord, SessionRepository, StableStore, StoreError, StoreIdentity,
    WriterIdentity,
};
use tokio::sync::{mpsc, watch};

use crate::{
    fencing::{self, FenceBackend, Membership},
    journal::SeedJournal,
};

pub const OP_TIMEOUT: Duration = Duration::from_secs(30);
pub const SESSION_LIMIT: usize = 4096;
const RETRIES: usize = 8;
/// Most checkpoint objects removed before one checkpoint write. The first pass
/// after an upgrade may find a long backlog. Later passes find two objects.
const CHECKPOINT_COLLECT_BATCH: usize = 4096;

/// Kept by the daemon after a worker stops. An unknown write is not a rollback.
#[derive(Clone, Default)]
pub struct Attempts(Arc<std::sync::Mutex<AttemptState>>);
#[derive(Default)]
struct AttemptState {
    active: Option<(String, osdc::ObjectOperation)>,
    uncertain: Vec<(String, osdc::ObjectOperation)>,
    command: Option<Command>,
    format: Option<store::FormatInspection>,
    control: Option<store::ControlInspection>,
    sessions: Option<store::SessionsInspection>,
    opened: Option<store::OpenedShard>,
    acquired: Option<AcquiredSessions>,
    upgrade_id: Option<[u8; 16]>,
}

#[derive(Clone)]
struct NativeWatch {
    rx: watch::Receiver<Authority>,
    expected: Membership,
    creating: Arc<std::sync::atomic::AtomicBool>,
}
impl NativeWatch {
    fn check(&self) -> Result<(), StoreError> {
        check_authority(
            &self.rx,
            self.expected,
            self.creating.load(std::sync::atomic::Ordering::Relaxed),
        )
    }
}
fn check_authority(
    rx: &watch::Receiver<Authority>,
    expected: Membership,
    creating: bool,
) -> Result<(), StoreError> {
    let now = *rx.borrow();
    if now.membership != Some(expected)
        || !now.healthy
        || (creating && now.state != MdsState::CREATING)
        || !matches!(
            now.state,
            MdsState::CREATING
                | MdsState::STARTING
                | MdsState::REPLAY
                | MdsState::RESOLVE
                | MdsState::RECONNECT
                | MdsState::REJOIN
                | MdsState::CLIENTREPLAY
                | MdsState::ACTIVE
                | MdsState::STOPPING
        )
    {
        return Err(StoreError::Fenced);
    }
    Ok(())
}

pub struct SharedBackend<B>(Arc<B>, Option<NativeWatch>, Attempts);
impl<B> Clone for SharedBackend<B> {
    fn clone(&self) -> Self {
        Self(self.0.clone(), self.1.clone(), self.2.clone())
    }
}
impl<B> SharedBackend<B> {
    pub fn new(backend: B) -> Self {
        Self(Arc::new(backend), None, Attempts::default())
    }
    fn watched(mut self, watch: NativeWatch, attempts: Attempts) -> Self {
        self.1 = Some(watch);
        self.2 = attempts;
        self
    }
    fn check(&self) -> Result<(), StoreError> {
        self.1.as_ref().map_or(Ok(()), NativeWatch::check)
    }
}
impl<B: Backend + Sync + Send> Backend for SharedBackend<B> {
    async fn operate(
        &self,
        object: &str,
        op: osdc::ObjectOperation,
    ) -> Result<osdc::OpReply, StoreError> {
        self.check()?;
        let mutation = op.has_write();
        if mutation {
            let mut held = self.2.0.lock().map_err(|_| StoreError::Io)?;
            // Each attempt is bounded. Retained entries include exact native args.
            if held.uncertain.len() >= 128 {
                return Err(StoreError::Capacity);
            }
            held.active = Some((object.to_string(), op.clone()));
        }
        let result = self.0.operate(object, op).await;
        let authority = self.check();
        if mutation {
            let mut held = self.2.0.lock().map_err(|_| StoreError::Io)?;
            if (authority.is_err() || matches!(result, Err(StoreError::UnknownOutcome)))
                && let Some(active) = held.active.take()
                && !held.uncertain.contains(&active)
            {
                held.uncertain.push(active);
            }
            held.active = None;
        }
        authority?;
        result
    }
}
impl<B: PoolListing + Sync + Send> PoolListing for SharedBackend<B> {
    type Cursor = B::Cursor;
    async fn list_pool_page(
        &self,
        cursor: Option<Self::Cursor>,
        count: u32,
        bytes: usize,
    ) -> Result<store::PoolPage<Self::Cursor>, osdc::PoolListError> {
        self.check()
            .map_err(|_| osdc::PoolListError::Io(osdc::OpError::Blocklisted))?;
        let result = self.0.list_pool_page(cursor, count, bytes).await;
        self.check()
            .map_err(|_| osdc::PoolListError::Io(osdc::OpError::Blocklisted))?;
        result
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Authority {
    pub membership: Option<Membership>,
    pub state: MdsState,
    pub healthy: bool,
}
pub struct Gate {
    pub rx: watch::Receiver<Authority>,
    pub expected: Membership,
}
impl Gate {
    pub async fn wait(&mut self, creating: bool) -> Result<(), StoreError> {
        check_authority(&self.rx, self.expected, creating)
    }
}

macro_rules! retry_unknown {
    ($gate:expr, $creating:expr, $operation:expr) => {{
        let mut attempts = 0;
        loop {
            $gate.wait($creating).await?;
            match $operation.await {
                Err(StoreError::UnknownOutcome) if attempts < RETRIES => {
                    attempts += 1;
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
                result => break result,
            }
        }
    }};
}

pub struct Loaded {
    pub identity: StoreIdentity,
    pub owner: OwnerToken,
    pub tail: u64,
    pub checkpoint: CheckpointDescriptor,
    pub state: EngineCheckpoint,
    pub records: Vec<(u64, JournalRecord)>,
    pub sessions: RankSessionState,
    pub initial_range: InoRange,
    pub barrier: u32,
}

#[derive(Clone)]
pub enum CommandKind {
    Append {
        seq: u64,
        body: Bytes,
    },
    /// Group commit: consecutive records from `first` in one store append.
    AppendBatch {
        first: u64,
        bodies: Vec<Bytes>,
    },
    TrimInitial,
    Open(NewSessionRecord),
    Closing(SessionKey),
    Closed {
        key: SessionKey,
        cleanup_seq: u64,
    },
    Checkpoint(EngineCheckpoint),
    /// Write the directory objects changed since the last flush, publish
    /// the WAL tail as the expiry point and trim. Needs no engine image.
    Flush,
}
#[derive(Clone)]
pub struct Command {
    pub owner: OwnerToken,
    pub operation: u64,
    pub kind: CommandKind,
}
pub enum EventKind {
    Loaded(Box<Loaded>),
    /// A shard stream other than shard 0 is open and loaded.
    ShardLoaded(Box<ShardLoaded>),
    Committed(u64),
    InitialTrimmed(u64),
    Opened(SessionRecord),
    Closing(SessionKey),
    Closed {
        key: SessionKey,
        cleanup_seq: u64,
    },
    Checkpoint(CheckpointDescriptor),
    Capacity(&'static str),
    Failed(StoreError),
}
pub struct Event {
    pub membership: Membership,
    pub owner: Option<OwnerToken>,
    pub operation: u64,
    /// The stream the event belongs to. Shard 0 holds the rank tables.
    pub shard: u64,
    pub kind: EventKind,
}

pub struct Start {
    pub identity: StoreIdentity,
    pub writer: WriterIdentity,
    pub config: EngineConfig,
    pub creating: bool,
    pub upgrade_retry_targets: bool,
    pub attempts: Attempts,
    pub failure_epoch: u32,
    pub limits: Limits,
    pub operation: u64,
    /// Keep metadata in directory objects (`design/dirstore.md`) instead of
    /// full-image checkpoints. A full image converts at its next checkpoint.
    pub directory_objects: bool,
}

struct Opened<B> {
    store: StableStore<SharedBackend<B>>,
    repository: SessionRepository<SharedBackend<B>>,
    acquired: AcquiredSessions,
    loaded: Loaded,
    /// Present once the published descriptor names directory objects.
    fold: Option<store::dirimage::Fold>,
}

pub fn rank_owner(membership: Membership) -> Result<RankOwner, StoreError> {
    if membership.rank != 0 || membership.gid == 0 || membership.incarnation <= 0 {
        return Err(StoreError::Fenced);
    }
    Ok(RankOwner {
        rank: 0,
        incarnation: membership.incarnation as u64,
        gid: membership.gid,
    })
}

pub fn operation_id(gid: u64, operation: u64) -> [u8; 16] {
    let mut id = [0; 16];
    id[..8].copy_from_slice(&gid.to_le_bytes());
    id[8..].copy_from_slice(&operation.to_le_bytes());
    id
}

async fn prove_writers<F: FenceBackend>(
    fence: &F,
    writers: Vec<(WriterIdentity, u32)>,
    current: &WriterIdentity,
    failure_epoch: u32,
    check: &(impl Fn() -> Result<(), StoreError> + Send + Sync),
) -> Result<Vec<FencedWriter>, StoreError> {
    let mut proofs: Vec<FencedWriter> = Vec::new();
    for (writer, previous_epoch) in writers {
        check()?;
        if writer == *current {
            continue;
        }
        if writer.rank_owner == current.rank_owner {
            return Err(StoreError::Fenced);
        }
        if writer.addresses.0.is_empty() {
            return Err(StoreError::Corrupt);
        }
        let mut epoch = failure_epoch.max(previous_epoch);
        for addr in &writer.addresses.0 {
            if addr
                .addr
                .is_none_or(|socket| socket.port() == 0 || socket.ip().is_unspecified())
                || current.addresses.0.contains(addr)
            {
                return Err(StoreError::Corrupt);
            }
            epoch = epoch.max(
                fencing::fence_checked(fence, addr, epoch, &|| check().map_err(|e| e.to_string()))
                    .await
                    .map_err(|_| StoreError::Fenced)?,
            );
        }
        if epoch == 0 {
            return Err(StoreError::Fenced);
        }
        if let Some(old) = proofs.iter_mut().find(|p| p.writer == writer) {
            old.verified_osd_epoch = old.verified_osd_epoch.max(epoch);
        } else {
            proofs.push(FencedWriter {
                writer,
                verified_osd_epoch: epoch,
            });
        }
    }
    check()?;
    fence.raise_barrier(
        proofs
            .iter()
            .map(|p| p.verified_osd_epoch)
            .max()
            .unwrap_or(failure_epoch),
    );
    Ok(proofs)
}

fn proof(proofs: &[FencedWriter], writer: &WriterIdentity) -> Result<FencedWriter, StoreError> {
    proofs
        .iter()
        .find(|p| &p.writer == writer)
        .cloned()
        .ok_or(StoreError::Fenced)
}

async fn open<B: Backend + PoolListing + Sync + Send, F: FenceBackend>(
    backend: SharedBackend<B>,
    start: &Start,
    gate: &mut Gate,
    fence: &F,
) -> Result<Opened<B>, StoreError> {
    gate.wait(start.creating).await?;
    if start.config.retry_limits.max_completions == 0
        || start
            .config
            .retry_limits
            .max_completions
            .checked_add(1)
            .is_none()
        || start.config.retry_limits.max_bytes == 0
        || start
            .config
            .retry_limits
            .max_bytes
            .checked_add(8 << 20)
            .is_none()
    {
        return Err(StoreError::Capacity);
    }
    let watch = NativeWatch {
        rx: gate.rx.clone(),
        expected: gate.expected,
        creating: Arc::new(std::sync::atomic::AtomicBool::new(start.creating)),
    };
    let check_authority = || watch.check();
    let backend = backend.watched(watch.clone(), start.attempts.clone());
    let bootstrap = BootstrapStore::new(backend.clone(), start.identity.clone());
    let mut store = StableStore::new(
        backend.clone(),
        start.identity.clone(),
        start.limits.clone(),
    )?;
    let mut repository = SessionRepository::new(backend, start.identity.clone(), 0, SESSION_LIMIT)?;
    let mut format = match retry_unknown!(gate, start.creating, bootstrap.inspect_format())? {
        Some(format) => format,
        None if start.creating => {
            // Constructors that create a root are exclusive to fresh bootstrap.
            let mut seed = Engine::new(start.config.clone(), SeedJournal::new())
                .checkpoint()
                .map_err(|_| StoreError::Corrupt)?;
            // The frozen root-only bootstrap is explicitly Legacy2. It has no
            // sessions or retry history. Its completing process cannot serve it.
            seed.recovery_semantics = RecoverySemantics::Legacy2;
            let rank = start.writer.rank_owner;
            let owner = OwnerToken {
                shard_epoch: 1,
                rank: rank.rank,
                incarnation: rank.incarnation,
                gid: rank.gid,
            };
            let plan = BootstrapPlan::new(
                operation_id(rank.gid, start.operation),
                start.identity.clone(),
                seed,
                start.config.ino_lease,
                owner,
                start.writer.clone(),
            )?;
            retry_unknown!(
                gate,
                true,
                bootstrap.begin_bootstrap(plan.clone(), start.writer.clone())
            )?
        }
        None => return Err(StoreError::MissingState),
    };
    if format.phase == FormatPhase::Preparing && !start.creating {
        return Err(StoreError::MissingState);
    }
    let mut control = match retry_unknown!(gate, start.creating, store.inspect_control()) {
        Ok(c) => Some(c),
        Err(StoreError::MissingState) if format.phase == FormatPhase::Preparing => None,
        Err(e) => return Err(e),
    };
    let mut sessions = match retry_unknown!(gate, start.creating, repository.inspect_sessions()) {
        Ok(c) => Some(c),
        Err(StoreError::MissingState) if format.phase == FormatPhase::Preparing => None,
        Err(e) => return Err(e),
    };
    {
        let mut held = start.attempts.0.lock().map_err(|_| StoreError::Io)?;
        held.format = Some(format.clone());
        held.control = control.clone();
        held.sessions = sessions.clone();
    }
    let completing_seed = format.phase == FormatPhase::Preparing;
    let adoption = format.required_semantics == RecoverySemantics::Legacy2
        || format.phase == FormatPhase::UpgradingRetryTargets;
    if !completing_seed && adoption {
        if !start.upgrade_retry_targets {
            return Err(StoreError::UpgradeRequired);
        }
        // Eligibility uses the independent pre-acquisition snapshots.
        let mut previous = vec![&format.writer];
        if let Some(p) = &format.predecessor {
            previous.push(&p.writer);
        }
        if let Some(c) = &control {
            previous.push(&c.writer);
            if let Some(p) = &c.predecessor {
                previous.push(&p.writer);
            }
        }
        if let Some(c) = &sessions {
            previous.push(&c.writer);
            if let Some(p) = &c.predecessor {
                previous.push(&p.writer);
            }
        }
        if let Some(p) = &format.retry_upgrade {
            previous.push(&p.prepared_by);
        }
        if previous.iter().any(|w| {
            w.rank_owner.gid == start.writer.rank_owner.gid
                || w.rank_owner.incarnation >= start.writer.rank_owner.incarnation
        }) {
            return Err(StoreError::UpgradeRequired);
        }
    }
    let writers = |format: &store::FormatInspection,
                   control: &Option<store::ControlInspection>,
                   sessions: &Option<store::SessionsInspection>| {
        let mut writers = vec![(format.writer.clone(), 0)];
        if let Some(p) = &format.predecessor {
            writers.push((p.writer.clone(), p.verified_osd_epoch));
        }
        if let Some(p) = &format.retry_upgrade {
            writers.push((p.prepared_by.clone(), 0));
        }
        if let Some(c) = control {
            writers.push((c.writer.clone(), 0));
            if let Some(p) = &c.predecessor {
                writers.push((p.writer.clone(), p.verified_osd_epoch));
            }
        }
        if let Some(c) = sessions {
            writers.push((c.writer.clone(), 0));
            if let Some(p) = &c.predecessor {
                writers.push((p.writer.clone(), p.verified_osd_epoch));
            }
        }
        writers
    };
    let mut proofs = prove_writers(
        fence,
        writers(&format, &control, &sessions),
        &start.writer,
        start.failure_epoch,
        &check_authority,
    )
    .await?;
    if format.writer != start.writer {
        let predecessor = proof(&proofs, &format.writer)?;
        format = retry_unknown!(
            gate,
            start.creating,
            bootstrap.acquire_format(&format, start.writer.clone(), predecessor.clone())
        )?;
        start.attempts.0.lock().map_err(|_| StoreError::Io)?.format = Some(format.clone());
    }
    let mut prepared_open = None;
    if format.phase == FormatPhase::Preparing {
        let candidate = control
            .as_ref()
            .map(|c| c.owner)
            .unwrap_or(format.plan.initial_owner);
        let rank = start.writer.rank_owner;
        let candidate = OwnerToken {
            shard_epoch: candidate.shard_epoch,
            rank: rank.rank,
            incarnation: rank.incarnation,
            gid: rank.gid,
        };
        match retry_unknown!(gate, true, bootstrap.resume_bootstrap(&format, candidate)) {
            Ok(opened) => prepared_open = Some(opened),
            // The reviewed bootstrap protocol requires separate guard acquisition.
            Err(StoreError::Fenced) => {}
            Err(e) => return Err(e),
        }
        control = Some(retry_unknown!(gate, true, store.inspect_control())?);
        sessions = Some(retry_unknown!(gate, true, repository.inspect_sessions())?);
        proofs.extend(
            prove_writers(
                fence,
                writers(&format, &control, &sessions),
                &start.writer,
                start.failure_epoch,
                &check_authority,
            )
            .await?,
        );
    }
    let control = control.ok_or(StoreError::MissingState)?;
    let sessions = sessions.ok_or(StoreError::MissingState)?;
    let rank = start.writer.rank_owner;
    let mut opened = if control.writer == start.writer {
        prepared_open
    } else {
        let owner = OwnerToken {
            shard_epoch: control
                .owner
                .shard_epoch
                .checked_add(1)
                .ok_or(StoreError::Capacity)?,
            rank: rank.rank,
            incarnation: rank.incarnation,
            gid: rank.gid,
        };
        let predecessor = proof(&proofs, &control.writer)?;
        Some(retry_unknown!(
            gate,
            start.creating,
            store.open(&control, owner, start.writer.clone(), predecessor.clone())
        )?)
    };
    let mut acquired = if sessions.writer == start.writer {
        AcquiredSessions { control: sessions }
    } else {
        let predecessor = proof(&proofs, &sessions.writer)?;
        retry_unknown!(
            gate,
            start.creating,
            repository.acquire_sessions(&sessions, rank, start.writer.clone(), predecessor.clone())
        )?
    };
    if format.phase == FormatPhase::Preparing {
        let owner = match &opened {
            Some(o) => o.owner,
            None => control.owner,
        };
        opened = Some(retry_unknown!(
            gate,
            true,
            bootstrap.resume_bootstrap(&format, owner)
        )?);
        format = retry_unknown!(gate, true, bootstrap.publish_ready(&format))?;
    }
    let mut opened = opened.ok_or(StoreError::Fenced)?;
    {
        let mut held = start.attempts.0.lock().map_err(|_| StoreError::Io)?;
        held.format = Some(format.clone());
        held.opened = Some(opened.clone());
        held.acquired = Some(acquired.clone());
    }
    if completing_seed {
        retry_unknown!(gate, true, bootstrap.validate_ready(&format))?;
        return Err(StoreError::UpgradeRequired);
    }
    if adoption {
        let id = format
            .retry_upgrade
            .as_ref()
            .map_or(operation_id(rank.gid, start.operation), |p| p.id);
        start
            .attempts
            .0
            .lock()
            .map_err(|_| StoreError::Io)?
            .upgrade_id = Some(id);
        let ready = retry_unknown!(
            gate,
            start.creating,
            bootstrap.upgrade_retry_targets(
                &format,
                &mut store,
                &mut repository,
                &opened,
                &acquired,
                &start.config,
                id,
                &check_authority
            )
        )?;
        format = ready.format;
        opened = ready.opened;
        acquired = ready.sessions;
        let mut held = start.attempts.0.lock().map_err(|_| StoreError::Io)?;
        held.format = Some(format.clone());
        held.opened = Some(opened.clone());
        held.acquired = Some(acquired.clone());
    }
    retry_unknown!(gate, start.creating, bootstrap.validate_ready(&format))?;
    let objects = opened.checkpoint.as_ref().is_some_and(|d| d.is_objects());
    let (state, records, fold) = if objects {
        // The tail is folded into the objects; the engine restores at it.
        let max_value = start.limits.max_record_bytes;
        let (state, fold) =
            retry_unknown!(gate, start.creating, store.load_objects(&opened, max_value))?;
        (state, Vec::new(), Some(fold))
    } else {
        let (state, records) = retry_unknown!(gate, start.creating, store.load(&opened))?;
        (state, records, None)
    };
    let rank_sessions = retry_unknown!(gate, start.creating, repository.load_sessions(&acquired))?;
    if format.required_semantics != RecoverySemantics::RetainedTargets3
        || opened.required_semantics != format.required_semantics
        || acquired.control.required_semantics != format.required_semantics
        || state.recovery_semantics != format.required_semantics
        || records
            .iter()
            .any(|(_, record)| record.recovery_semantics != format.required_semantics)
    {
        return Err(StoreError::Corrupt);
    }
    let mut barrier = proofs
        .iter()
        .map(|p| p.verified_osd_epoch)
        .max()
        .unwrap_or(start.failure_epoch);
    // A persisted Closing row can still own dirty writers. Restart must prove
    // their exclusion before resuming its engine cleanup.
    for row in &rank_sessions.records {
        if row.lifecycle != SessionLifecycle::Closing {
            continue;
        }
        if row.identity.peer_addresses.0.is_empty() {
            return Err(StoreError::Corrupt);
        }
        for addr in &row.identity.peer_addresses.0 {
            gate.wait(start.creating).await?;
            barrier = barrier.max(
                fencing::fence_checked(fence, addr, barrier, &|| {
                    check_authority().map_err(|e| e.to_string())
                })
                .await
                .map_err(|_| StoreError::Fenced)?,
            );
        }
    }
    fence.raise_barrier(barrier);
    check_authority()?;
    watch
        .creating
        .store(false, std::sync::atomic::Ordering::Relaxed);
    let loaded = Loaded {
        identity: start.identity.clone(),
        owner: opened.owner,
        tail: opened.tail,
        checkpoint: opened.checkpoint.ok_or(StoreError::MissingState)?,
        state,
        records,
        sessions: rank_sessions,
        initial_range: format.plan.initial_range,
        barrier,
    };
    Ok(Opened {
        store,
        repository,
        acquired,
        loaded,
        fold,
    })
}

async fn trim<B: Backend + Sync + Send>(
    store: &StableStore<SharedBackend<B>>,
    owner: OwnerToken,
    descriptor: &CheckpointDescriptor,
    from: u64,
    page: usize,
    gate: &mut Gate,
) -> Result<(), StoreError> {
    let mut cursor = from;
    while cursor < descriptor.covered_seq {
        let end = cursor
            .saturating_add(page as u64)
            .min(descriptor.covered_seq);
        let sequences: Vec<_> = (cursor + 1..=end).collect();
        retry_unknown!(gate, false, store.trim(owner, descriptor, &sequences))?;
        cursor = end;
    }
    Ok(())
}

/// Fold committed bodies into the directory-object fold, if there is one.
fn fold_bodies(
    fold: &mut Option<store::dirimage::Fold>,
    first: u64,
    bodies: &[Bytes],
) -> Result<(), StoreError> {
    let Some(fold) = fold else {
        return Ok(());
    };
    for (i, body) in bodies.iter().enumerate() {
        let record = store::record::decode_record(body).map_err(|_| StoreError::Corrupt)?;
        fold.fold(first + i as u64, &record).map_err(|e| match e {
            store::dirimage::FoldError::Store(e) => e,
            _ => StoreError::Corrupt,
        })?;
    }
    Ok(())
}

pub async fn worker<
    B: Backend + PoolListing + Sync + Send + 'static,
    F: FenceBackend + Send + 'static,
>(
    backend: B,
    start: Start,
    mut gate: Gate,
    fence: F,
    commands: mpsc::Receiver<Command>,
    events: mpsc::Sender<Event>,
) {
    let membership = gate.expected;
    let startup_operation = start.operation;
    let result = open(SharedBackend::new(backend), &start, &mut gate, &fence).await;
    let opened = match result {
        Ok(opened) => opened,
        Err(error) => {
            let _ = events
                .send(Event {
                    membership,
                    owner: None,
                    operation: startup_operation,
                    shard: 0,
                    kind: EventKind::Failed(error),
                })
                .await;
            return;
        }
    };
    let owner = opened.loaded.owner;
    let descriptor = opened.loaded.checkpoint.clone();
    let tail = opened.loaded.tail;
    // Channel capacity can wait. Only the final synchronous watch check can
    // authorize publication after that wait.
    let Ok(slot) = events.reserve().await else {
        return;
    };
    let publication_watch = NativeWatch {
        rx: gate.rx.clone(),
        expected: membership,
        creating: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    };
    if publication_watch.check().is_err() {
        slot.send(Event {
            membership,
            owner: None,
            operation: startup_operation,
            shard: 0,
            kind: EventKind::Failed(StoreError::Fenced),
        });
        return;
    }
    slot.send(Event {
        membership,
        owner: Some(owner),
        operation: startup_operation,
        shard: 0,
        kind: EventKind::Loaded(Box::new(opened.loaded)),
    });
    let served = Served {
        store: opened.store,
        sessions: Some(RankSessions {
            repository: opened.repository,
            acquired: opened.acquired,
        }),
        fold: opened.fold,
    };
    serve(
        served,
        owner,
        descriptor,
        tail,
        &start,
        gate,
        publication_watch,
        commands,
        events,
    )
    .await;
}

/// Store handles one worker serves after its stream is open.
struct Served<B> {
    store: StableStore<SharedBackend<B>>,
    /// The rank session table. Only the shard 0 worker holds it.
    sessions: Option<RankSessions<B>>,
    fold: Option<store::dirimage::Fold>,
}

struct RankSessions<B> {
    repository: SessionRepository<SharedBackend<B>>,
    acquired: AcquiredSessions,
}

/// Run the commands of one stream in order, one event for each command.
/// The worker stops after the first failure.
#[allow(clippy::too_many_arguments)]
async fn serve<B: Backend + PoolListing + Sync + Send + 'static>(
    mut opened: Served<B>,
    owner: OwnerToken,
    mut descriptor: CheckpointDescriptor,
    mut tail: u64,
    start: &Start,
    mut gate: Gate,
    publication_watch: NativeWatch,
    mut commands: mpsc::Receiver<Command>,
    events: mpsc::Sender<Event>,
) {
    let membership = gate.expected;
    let shard = opened.store.shard();
    let mut trimmed = 0;
    while let Some(command) = commands.recv().await {
        if command.owner != owner {
            continue;
        }
        if let Ok(mut held) = start.attempts.0.lock() {
            held.command = Some(command.clone());
        }
        let result: Result<EventKind, StoreError> = async {
            gate.wait(false).await?;
            match command.kind {
                CommandKind::Append { seq, body } => {
                    if seq != tail + 1 {
                        return Err(StoreError::Corrupt);
                    }
                    let id = operation_id(owner.gid, seq);
                    // Repeated append arguments retain the same pending batch and identity.
                    let records = [body];
                    let committed = retry_unknown!(
                        &mut gate,
                        false,
                        opened.store.append(owner, tail, id, &records)
                    )?;
                    if committed != seq {
                        return Err(StoreError::Corrupt);
                    }
                    tail = committed;
                    fold_bodies(&mut opened.fold, seq, &records)?;
                    Ok(EventKind::Committed(committed))
                }
                CommandKind::AppendBatch { first, bodies } => {
                    if first != tail + 1 || bodies.is_empty() {
                        return Err(StoreError::Corrupt);
                    }
                    let last = first + bodies.len() as u64 - 1;
                    // The batch identity names the first record. A repeated
                    // call retains the same pending batch.
                    let id = operation_id(owner.gid, first);
                    let committed = retry_unknown!(
                        &mut gate,
                        false,
                        opened.store.append(owner, tail, id, &bodies)
                    )?;
                    if committed != last {
                        return Err(StoreError::Corrupt);
                    }
                    tail = committed;
                    fold_bodies(&mut opened.fold, first, &bodies)?;
                    Ok(EventKind::Committed(committed))
                }
                CommandKind::TrimInitial => {
                    trim(
                        &opened.store,
                        owner,
                        &descriptor,
                        0,
                        start.limits.trim_keys.max(start.limits.page_keys),
                        &mut gate,
                    )
                    .await?;
                    trimmed = descriptor.covered_seq;
                    Ok(EventKind::InitialTrimmed(trimmed))
                }
                CommandKind::Open(record) => {
                    let s = opened.sessions.as_mut().ok_or(StoreError::WrongFormat)?;
                    let before = s.acquired.control.revision;
                    let (key, revision) = retry_unknown!(
                        &mut gate,
                        false,
                        s.repository.open_session_record(
                            &s.acquired,
                            before,
                            record.clone()
                        )
                    )?;
                    s.acquired.control.revision = revision;
                    Ok(EventKind::Opened(SessionRecord {
                        key,
                        identity: record,
                        lifecycle: SessionLifecycle::Open,
                        cleanup_seq: None,
                    }))
                }
                CommandKind::Closing(key) => {
                    let s = opened.sessions.as_mut().ok_or(StoreError::WrongFormat)?;
                    let before = s.acquired.control.revision;
                    let revision = retry_unknown!(
                        &mut gate,
                        false,
                        s
                            .repository
                            .mark_session_closing(&s.acquired, before, key)
                    )?;
                    s.acquired.control.revision = revision;
                    Ok(EventKind::Closing(key))
                }
                CommandKind::Closed { key, cleanup_seq } => {
                    let s = opened.sessions.as_mut().ok_or(StoreError::WrongFormat)?;
                    let before = s.acquired.control.revision;
                    let revision = retry_unknown!(
                        &mut gate,
                        false,
                        s.repository.mark_session_closed(
                            &s.acquired,
                            before,
                            key,
                            cleanup_seq
                        )
                    )?;
                    s.acquired.control.revision = revision;
                    Ok(EventKind::Closed { key, cleanup_seq })
                }
                CommandKind::Checkpoint(_) | CommandKind::Flush
                    if start.directory_objects || opened.fold.is_some() =>
                {
                    let page = start.limits.trim_keys.max(start.limits.page_keys);
                    let covered = match (&command.kind, &mut opened.fold) {
                        (_, Some(fold)) => {
                            // Every committed record is folded, so the tail is covered
                            // once the delta is written.
                            if fold.last_seq() != tail {
                                return Err(StoreError::Corrupt);
                            }
                            let delta = fold.take();
                            retry_unknown!(&mut gate, false, opened.store.write_delta(&delta))
                                .inspect_err(|error| tracing::warn!(%error, tail, "directory flush failed"))?;
                            tail
                        }
                        (CommandKind::Checkpoint(state), None) => {
                            // Conversion: the engine image becomes directory objects.
                            if state.covered_seq != tail {
                                return Err(StoreError::Corrupt);
                            }
                            let max_value = start.limits.max_record_bytes;
                            let set = store::dirimage::encode_image(state, opened.store.shard(), max_value)?;
                            retry_unknown!(
                                &mut gate,
                                false,
                                opened.store.write_image(&set, state.covered_seq)
                            )
                            .inspect_err(|error| tracing::warn!(%error, tail, "directory conversion failed"))?;
                            opened.fold = Some(store::dirimage::Fold::new(state, opened.store.shard(), max_value));
                            tracing::info!(objects = set.len(), tail, "converted the checkpoint image to directory objects");
                            tail
                        }
                        (_, None) => return Err(StoreError::Corrupt),
                    };
                    if descriptor.is_objects() && descriptor.covered_seq == covered {
                        return Ok(EventKind::Checkpoint(descriptor.clone()));
                    }
                    let generation = descriptor
                        .generation
                        .checked_add(1)
                        .ok_or(StoreError::Capacity)?;
                    let next = store::CheckpointDescriptor::shard_objects(opened.store.shard(), generation, covered);
                    retry_unknown!(
                        &mut gate,
                        false,
                        opened
                            .store
                            .publish_checkpoint(owner, descriptor.generation, &next)
                    )
                    .inspect_err(|error| tracing::warn!(%error, generation, tail, "expiry publication failed"))?;
                    match opened
                        .store
                        .collect_checkpoints(owner, CHECKPOINT_COLLECT_BATCH)
                        .await
                    {
                        Ok(removed) if removed > 0 => {
                            tracing::info!(removed, "collected old checkpoint objects")
                        }
                        Ok(_) => {}
                        Err(StoreError::Fenced) => return Err(StoreError::Fenced),
                        Err(error) => tracing::warn!(%error, "checkpoint collection failed"),
                    }
                    trim(&opened.store, owner, &next, trimmed, page, &mut gate)
                        .await
                        .inspect_err(|error| tracing::warn!(%error, generation, trimmed, "expiry trim failed"))?;
                    trimmed = next.covered_seq;
                    descriptor = next.clone();
                    Ok(EventKind::Checkpoint(next))
                }
                CommandKind::Flush => Err(StoreError::WrongFormat),
                CommandKind::Checkpoint(state) => {
                    if state.covered_seq != tail {
                        return Err(StoreError::Corrupt);
                    }
                    let generation = descriptor
                        .generation
                        .checked_add(1)
                        .ok_or(StoreError::Capacity)?;
                    // Remove generations that recovery can no longer read. This
                    // runs before the write so that the backlog check sees the
                    // space. Only a lost owner stops the checkpoint. Any other
                    // failure leaves the objects for the next pass.
                    match opened
                        .store
                        .collect_checkpoints(owner, CHECKPOINT_COLLECT_BATCH)
                        .await
                    {
                        Ok(removed) if removed > 0 => {
                            tracing::info!(removed, "collected old checkpoint objects")
                        }
                        Ok(_) => {}
                        Err(StoreError::Fenced) => return Err(StoreError::Fenced),
                        Err(error) => {
                            tracing::warn!(%error, "checkpoint collection failed")
                        }
                    }
                    let next = retry_unknown!(
                        &mut gate,
                        false,
                        opened.store.write_checkpoint(owner, generation, &state)
                    )
                    .inspect_err(
                        |error| tracing::warn!(%error, generation, tail, "checkpoint write failed"),
                    )?;
                    retry_unknown!(
                        &mut gate,
                        false,
                        opened
                            .store
                            .publish_checkpoint(owner, descriptor.generation, &next)
                    )
                    .inspect_err(|error| {
                        tracing::warn!(%error, generation, tail, "checkpoint publication failed")
                    })?;
                    trim(
                        &opened.store,
                        owner,
                        &next,
                        trimmed,
                        start.limits.trim_keys.max(start.limits.page_keys),
                        &mut gate,
                    )
                    .await
                    .inspect_err(|error| {
                        tracing::warn!(%error, generation, trimmed, "checkpoint trim failed")
                    })?;
                    trimmed = next.covered_seq;
                    descriptor = next.clone();
                    Ok(EventKind::Checkpoint(next))
                }
            }
        }
        .await;
        let kind = match result {
            Ok(event) => event,
            Err(StoreError::Capacity) => EventKind::Capacity("store admission/checkpoint backlog"),
            Err(error) => EventKind::Failed(error),
        };
        let failed = matches!(kind, EventKind::Failed(_));
        let Ok(slot) = events.reserve().await else {
            return;
        };
        let kind = if !failed && publication_watch.check().is_err() {
            EventKind::Failed(StoreError::Fenced)
        } else {
            kind
        };
        let failed = matches!(kind, EventKind::Failed(_));
        slot.send(Event {
            membership,
            owner: Some(owner),
            operation: command.operation,
            shard,
            kind,
        });
        if !failed && let Ok(mut held) = start.attempts.0.lock() {
            held.command = None;
        }
        if failed {
            return;
        }
    }
}

/// State of one shard stream other than shard 0, as loaded at startup.
pub struct ShardLoaded {
    pub owner: OwnerToken,
    pub tail: u64,
    pub checkpoint: CheckpointDescriptor,
    pub state: EngineCheckpoint,
}

/// Open shard `shard` (1 and up) of an existing rank. A missing stream is
/// created empty; an existing one is taken over from its fenced writer.
/// Shards 1 and up always keep directory objects (`design/dirstore.md`).
async fn open_shard<B: Backend + PoolListing + Sync + Send, F: FenceBackend>(
    backend: SharedBackend<B>,
    start: &Start,
    shard: u64,
    gate: &mut Gate,
    fence: &F,
) -> Result<
    (
        StableStore<SharedBackend<B>>,
        ShardLoaded,
        store::dirimage::Fold,
    ),
    StoreError,
> {
    if shard == 0 {
        return Err(StoreError::WrongFormat);
    }
    gate.wait(false).await?;
    let watch = NativeWatch {
        rx: gate.rx.clone(),
        expected: gate.expected,
        creating: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    };
    let check_authority = || watch.check();
    let backend = backend.watched(watch.clone(), start.attempts.clone());
    let store =
        StableStore::for_shard(backend, start.identity.clone(), start.limits.clone(), shard)?;
    let rank = start.writer.rank_owner;
    let owner_at = |shard_epoch| OwnerToken {
        shard_epoch,
        rank: rank.rank,
        incarnation: rank.incarnation,
        gid: rank.gid,
    };
    let semantics = RecoverySemantics::RetainedTargets3;
    let opened = match retry_unknown!(gate, false, store.inspect_control()) {
        // A stream this writer created and never advanced, or none yet.
        Err(StoreError::MissingState) => retry_unknown!(
            gate,
            false,
            store.create_stream(owner_at(1), start.writer.clone(), semantics)
        )?,
        Ok(control) if control.writer == start.writer => retry_unknown!(
            gate,
            false,
            store.create_stream(owner_at(1), start.writer.clone(), semantics)
        )?,
        Ok(control) => {
            let mut writers = vec![(control.writer.clone(), 0)];
            if let Some(p) = &control.predecessor {
                writers.push((p.writer.clone(), p.verified_osd_epoch));
            }
            let proofs = prove_writers(
                fence,
                writers,
                &start.writer,
                start.failure_epoch,
                &check_authority,
            )
            .await?;
            let predecessor = proof(&proofs, &control.writer)?;
            let owner = owner_at(
                control
                    .owner
                    .shard_epoch
                    .checked_add(1)
                    .ok_or(StoreError::Capacity)?,
            );
            retry_unknown!(
                gate,
                false,
                store.open(&control, owner, start.writer.clone(), predecessor.clone())
            )?
        }
        Err(e) => return Err(e),
    };
    if opened.required_semantics != semantics {
        return Err(StoreError::Corrupt);
    }
    let max_value = start.limits.max_record_bytes;
    let (state, fold) = retry_unknown!(gate, false, store.load_objects(&opened, max_value))?;
    if state.recovery_semantics != semantics {
        return Err(StoreError::Corrupt);
    }
    check_authority()?;
    let loaded = ShardLoaded {
        owner: opened.owner,
        tail: opened.tail,
        checkpoint: opened.checkpoint.ok_or(StoreError::MissingState)?,
        state,
    };
    Ok((store, loaded, fold))
}

/// The store worker of shard `shard` (1 and up). It sends `ShardLoaded`
/// or `Failed` first, then serves appends and flushes like the shard 0
/// worker. Session table commands fail: shard 0 owns that table.
pub async fn shard_worker<
    B: Backend + PoolListing + Sync + Send + 'static,
    F: FenceBackend + Send + 'static,
>(
    backend: B,
    start: Start,
    shard: u64,
    mut gate: Gate,
    fence: F,
    commands: mpsc::Receiver<Command>,
    events: mpsc::Sender<Event>,
) {
    let membership = gate.expected;
    let operation = start.operation;
    let result = open_shard(
        SharedBackend::new(backend),
        &start,
        shard,
        &mut gate,
        &fence,
    )
    .await;
    let Ok(slot) = events.reserve().await else {
        return;
    };
    let publication_watch = NativeWatch {
        rx: gate.rx.clone(),
        expected: membership,
        creating: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    };
    let (store, loaded, fold) = match result.and_then(|r| publication_watch.check().map(|()| r)) {
        Ok(opened) => opened,
        Err(error) => {
            slot.send(Event {
                membership,
                owner: None,
                operation,
                shard,
                kind: EventKind::Failed(error),
            });
            return;
        }
    };
    let owner = loaded.owner;
    let descriptor = loaded.checkpoint.clone();
    let tail = loaded.tail;
    slot.send(Event {
        membership,
        owner: Some(owner),
        operation,
        shard,
        kind: EventKind::ShardLoaded(Box::new(loaded)),
    });
    let served = Served {
        store,
        sessions: None,
        fold: Some(fold),
    };
    serve(
        served,
        owner,
        descriptor,
        tail,
        &start,
        gate,
        publication_watch,
        commands,
        events,
    )
    .await;
}

/// Prefix needed for authoritative filesystem id discovery. Follows C++
/// MFSMap::encode_payload, FSMap::encode and Filesystem::encode (FSMap.cc).
pub fn decode_filesystems(mut front: Bytes) -> denc::Result<Vec<(u64, MdsMap)>> {
    let _epoch = u32::decode(&mut front)?;
    let mut frame = denc::decode_start(&mut front, 8, "FSMap")?;
    let b = &mut frame.body;
    let _epoch = u32::decode(b)?;
    let _next_id = u64::decode(b)?;
    let _legacy = i32::decode(b)?;
    let _compat = monc::CompatSet::decode(b)?;
    let _multiple = bool::decode(b)?;
    let count = u32::decode(b)?;
    let mut filesystems = Vec::new();
    // Never allocate from an unchecked wire count.
    for _ in 0..count.min(1024) {
        let mut fs = denc::decode_start(b, 2, "Filesystem")?;
        let id = i32::decode(&mut fs.body)?;
        let mut encoded = Bytes::decode(&mut fs.body)?;
        let map = MdsMap::decode(&mut encoded)?;
        if id < 0 || filesystems.iter().any(|(old, _)| *old == id as u64) {
            return Err(denc::DecodeError::Invalid {
                what: "Filesystem",
                detail: "invalid or duplicate id".into(),
            });
        }
        filesystems.push((id as u64, map));
    }
    if count > 1024 {
        return Err(denc::DecodeError::Invalid {
            what: "FSMap",
            detail: "filesystem count exceeds budget".into(),
        });
    }
    Ok(filesystems)
}

#[cfg(test)]
mod e1_tests;
#[cfg(test)]
mod fault_tests;
#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_backend::{Fence, MemoryBackend};

    async fn seed_only(backend: &MemoryBackend, start: Start, gate: Gate) {
        let operation = start.operation;
        let membership = gate.expected;
        let (_tx, commands) = mpsc::channel(16);
        let (events, mut rx) = mpsc::channel(1);
        worker(
            backend.clone(),
            start,
            gate,
            Fence::new(backend.clone()),
            commands,
            events,
        )
        .await;
        let event = rx.recv().await.unwrap();
        assert_eq!(event.operation, operation);
        assert_eq!(event.membership, membership);
        assert_eq!(event.owner, None);
        assert!(matches!(
            event.kind,
            EventKind::Failed(StoreError::UpgradeRequired)
        ));
        assert!(rx.recv().await.is_none());
    }

    pub(super) fn start(
        incarnation: u64,
        creating: bool,
    ) -> (Start, Gate, watch::Sender<Authority>) {
        let membership = Membership {
            rank: 0,
            incarnation: incarnation as i32,
            gid: incarnation,
        };
        let (tx, rx) = watch::channel(Authority {
            membership: Some(membership),
            state: if creating {
                MdsState::CREATING
            } else {
                MdsState::REPLAY
            },
            healthy: true,
        });
        let writer = WriterIdentity {
            rank_owner: rank_owner(membership).unwrap(),
            addresses: denc::EntityAddrVec(vec![denc::EntityAddr::new(
                denc::AddrType::LEGACY,
                "127.0.0.1:7402".parse().unwrap(),
                incarnation as u32,
            )]),
        };
        (
            Start {
                identity: StoreIdentity {
                    cluster_fsid: [7; 16],
                    filesystem_id: 3,
                    metadata_pool: 6,
                },
                writer,
                config: EngineConfig::default(),
                creating,
                upgrade_retry_targets: !creating,
                attempts: Attempts::default(),
                failure_epoch: 0,
                limits: Limits::default(),
                operation: 1,
                directory_objects: false,
            },
            Gate {
                rx,
                expected: membership,
            },
            tx,
        )
    }

    #[tokio::test]
    async fn bootstrap_restart_preserves_identity_and_fences_before_acquisition() {
        let backend = MemoryBackend::default();
        let (first, gate, _authority) = start(1, true);
        let identity = first.identity.clone();
        seed_only(&backend, first, gate).await;
        let bootstrap = BootstrapStore::new(backend.clone(), identity.clone());
        let mut original = bootstrap
            .inspect_format()
            .await
            .unwrap()
            .unwrap()
            .plan
            .root_state;
        // Expected logical root image after real B adoption. Only semantics changes.
        original.recovery_semantics = RecoverySemantics::RetainedTargets3;
        backend.memory.lock().unwrap().trace.clear();
        let (second, mut gate, _authority) = start(2, false);
        let restored = open(
            SharedBackend::new(backend.clone()),
            &second,
            &mut gate,
            &Fence::new(backend.clone()),
        )
        .await
        .unwrap();
        assert_eq!(restored.loaded.identity, identity);
        assert_eq!(restored.loaded.state, original);
        assert!(restored.loaded.records.is_empty());
        assert_eq!(restored.loaded.owner.shard_epoch, 2);
        let memory = backend.memory.lock().unwrap();
        let barrier = memory.trace.iter().position(|s| s == "barrier:9").unwrap();
        let first_write = memory
            .trace
            .iter()
            .position(|s| s.starts_with("write:"))
            .unwrap();
        assert!(barrier < first_write);
    }

    #[tokio::test]
    async fn missing_foreign_corrupt_and_failed_fence_never_create_namespace() {
        let backend = MemoryBackend::default();
        let (replay, mut gate, _authority) = start(2, false);
        assert!(matches!(
            open(
                SharedBackend::new(backend.clone()),
                &replay,
                &mut gate,
                &Fence::new(backend.clone())
            )
            .await,
            Err(StoreError::MissingState)
        ));
        assert_eq!(backend.memory.lock().unwrap().writes, 0);
        let (fresh, gate, _authority) = start(1, true);
        let fresh_identity = fresh.identity.clone();
        seed_only(&backend, fresh, gate).await;
        let before = backend.memory.lock().unwrap().writes;
        let (mut replay, mut gate, _authority) = start(2, false);
        let mut fence = Fence::new(backend.clone());
        fence.fail = true;
        assert!(matches!(
            open(
                SharedBackend::new(backend.clone()),
                &replay,
                &mut gate,
                &fence
            )
            .await,
            Err(StoreError::Fenced)
        ));
        assert_eq!(backend.memory.lock().unwrap().writes, before);
        replay.identity.filesystem_id += 1;
        assert!(
            open(
                SharedBackend::new(backend.clone()),
                &replay,
                &mut gate,
                &Fence::new(backend.clone())
            )
            .await
            .is_err()
        );
        assert_eq!(backend.memory.lock().unwrap().writes, before);
        backend
            .memory
            .lock()
            .unwrap()
            .objects
            .get_mut("rmds.format")
            .unwrap()
            .data = Bytes::from_static(b"corrupt");
        replay.identity = fresh_identity;
        assert!(
            open(
                SharedBackend::new(backend.clone()),
                &replay,
                &mut gate,
                &Fence::new(backend.clone())
            )
            .await
            .is_err()
        );
        assert_eq!(backend.memory.lock().unwrap().writes, before);
    }

    #[tokio::test]
    async fn partial_shard_acquisition_resumes_with_next_owner() {
        let backend = MemoryBackend::default();
        let (fresh, gate, _authority) = start(1, true);
        seed_only(&backend, fresh, gate).await;
        backend.memory.lock().unwrap().fail_write = Some("rmds.sessions.0".into());
        let (second, mut gate, _authority) = start(2, false);
        assert!(
            open(
                SharedBackend::new(backend.clone()),
                &second,
                &mut gate,
                &Fence::new(backend.clone())
            )
            .await
            .is_err()
        );
        let (third, mut gate, _authority) = start(3, false);
        let loaded = open(
            SharedBackend::new(backend.clone()),
            &third,
            &mut gate,
            &Fence::new(backend.clone()),
        )
        .await
        .unwrap()
        .loaded;
        assert_eq!(loaded.owner.gid, 3);
        assert_eq!(loaded.sessions.control.owner.gid, 3);
    }

    #[derive(Clone, Default)]
    struct Link(std::sync::Arc<std::sync::Mutex<Vec<denc::RawMessage>>>);
    impl crate::session::ClientLink for Link {
        fn send_raw(&self, raw: denc::RawMessage) -> bool {
            self.0.lock().unwrap().push(raw);
            true
        }
        fn features(&self) -> u64 {
            denc::features::ALL
        }
        fn peer_addr(&self) -> denc::EntityAddr {
            denc::EntityAddr::new(
                denc::AddrType::LEGACY,
                "127.0.0.1:4000".parse().unwrap(),
                42,
            )
        }
        fn authenticated_identity(&self) -> Option<(String, Bytes)> {
            Some(("client.42".into(), Bytes::new()))
        }
    }
    async fn event(rx: &mut mpsc::Receiver<Event>) -> Event {
        tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .unwrap()
            .unwrap()
    }
    fn apply(
        server: &mut crate::server::Server,
        sessions: &mut crate::session::SessionMap,
        event: Event,
    ) {
        server.on_storage_event(sessions, event.owner.unwrap(), event.operation, event.kind);
        assert!(server.fatal_error().is_none(), "{:?}", server.fatal_error());
    }
    async fn settle(
        server: &mut crate::server::Server,
        sessions: &mut crate::session::SessionMap,
        rx: &mut mpsc::Receiver<Event>,
    ) {
        for _ in 0..4096 {
            server.pump(sessions, 32);
            if server.pending_storage() > 0 {
                apply(server, sessions, event(rx).await);
            } else if !server.has_work() {
                return;
            }
        }
        panic!("production scheduler did not settle");
    }
    async fn running(
        backend: MemoryBackend,
    ) -> (
        crate::server::Server,
        crate::session::SessionMap,
        mpsc::Receiver<Event>,
        tokio::task::JoinHandle<()>,
        watch::Sender<Authority>,
    ) {
        running_with_keep(backend, 0).await
    }
    async fn running_with_keep(
        backend: MemoryBackend,
        checkpoint_keep: u64,
    ) -> (
        crate::server::Server,
        crate::session::SessionMap,
        mpsc::Receiver<Event>,
        tokio::task::JoinHandle<()>,
        watch::Sender<Authority>,
    ) {
        let (seed, gate, _seed_authority) = start(1, true);
        seed_only(&backend, seed, gate).await;
        let (mut start, gate, authority) = start(2, false);
        start.limits.checkpoint_keep = checkpoint_keep;
        let limits = start.limits.clone();
        let (tx, commands) = mpsc::channel(16);
        let (events, mut rx) = mpsc::channel(64);
        let task = tokio::spawn(worker(
            backend.clone(),
            start,
            gate,
            Fence::new(backend),
            commands,
            events,
        ));
        let loaded = match event(&mut rx).await.kind {
            EventKind::Loaded(loaded) => *loaded,
            _ => panic!("bootstrap failed"),
        };
        let server = crate::server::Server::from_loaded(
            "a".into(),
            1,
            1,
            loaded,
            EngineConfig::default(),
            &limits,
            tx,
            1,
            16,
            Duration::from_secs(30),
            false,
        )
        .unwrap();
        let mut sessions = crate::session::SessionMap::default();
        let mut server = server;
        settle(&mut server, &mut sessions, &mut rx).await;
        assert!(!server.try_finish_recovery(&mut sessions));
        assert!(server.recovery_structural_done());
        settle(&mut server, &mut sessions, &mut rx).await;
        assert!(server.try_finish_recovery(&mut sessions));
        server.pause_data_work(false);
        (server, sessions, rx, task, authority)
    }

    #[tokio::test]
    async fn real_worker_delays_open_reply_and_cleanup_close_until_durable_completions() {
        use denc::Message;
        let backend = MemoryBackend::default();
        let (mut server, mut sessions, mut rx, task, _authority) = running(backend.clone()).await;
        let link = Link::default();
        server.handle_session(
            &mut sessions,
            42,
            Box::new(link.clone()),
            proto::MClientSession::new(proto::SessionOp::REQUEST_OPEN, 0),
            vec![],
        );
        assert!(link.0.lock().unwrap().is_empty());
        assert!(sessions.get(42).is_none());
        let opened = event(&mut rx).await;
        let mut stale_owner = server.owner();
        stale_owner.gid += 10;
        server.on_storage_event(
            &mut sessions,
            stale_owner,
            opened.operation,
            EventKind::Failed(StoreError::Io),
        );
        assert!(server.fatal_error().is_none());
        assert!(link.0.lock().unwrap().is_empty());
        apply(&mut server, &mut sessions, opened);
        assert_eq!(
            proto::MClientSession::from_raw(link.0.lock().unwrap()[0].clone())
                .unwrap()
                .op,
            proto::SessionOp::OPEN
        );
        link.0.lock().unwrap().clear();
        let mut request = proto::MClientRequest::new(1, proto::MdsOp::MKDIR);
        request.path = proto::FilePath::new(1, "durable");
        request.head.flags = proto::request::request_flags::WANT_DENTRY;
        backend.memory.lock().unwrap().lose_append_reply = true;
        server.handle(&mut sessions, 42, proto::ClientMessage::Request(request));
        assert!(link.0.lock().unwrap().is_empty());
        let committed = event(&mut rx).await;
        assert!(matches!(committed.kind, EventKind::Committed(_)));
        assert!(link.0.lock().unwrap().is_empty());
        apply(&mut server, &mut sessions, committed);
        assert!(
            link.0
                .lock()
                .unwrap()
                .iter()
                .any(|raw| raw.msg_type == proto::msg_type::CLIENT_REPLY)
        );
        assert_eq!(
            backend.memory.lock().unwrap().appends,
            1,
            "unknown append must reconcile the original batch"
        );
        link.0.lock().unwrap().clear();
        let seq = sessions.get(42).unwrap().push_seq();
        server.handle_session(
            &mut sessions,
            42,
            Box::new(link.clone()),
            proto::MClientSession::new(proto::SessionOp::REQUEST_CLOSE, seq),
            vec![],
        );
        assert!(link.0.lock().unwrap().is_empty());
        let closing = event(&mut rx).await;
        assert!(matches!(closing.kind, EventKind::Closing(_)));
        apply(&mut server, &mut sessions, closing);
        assert!(link.0.lock().unwrap().is_empty());
        let cleanup = event(&mut rx).await;
        assert!(matches!(cleanup.kind, EventKind::Committed(_)));
        apply(&mut server, &mut sessions, cleanup);
        assert!(link.0.lock().unwrap().is_empty());
        let closed = event(&mut rx).await;
        assert!(matches!(closed.kind, EventKind::Closed { .. }));
        apply(&mut server, &mut sessions, closed);
        assert!(sessions.get(42).is_none());
        assert!(
            link.0
                .lock()
                .unwrap()
                .iter()
                .any(|raw| raw.msg_type == proto::msg_type::CLIENT_SESSION
                    && proto::MClientSession::from_raw(raw.clone()).unwrap().op
                        == proto::SessionOp::CLOSE)
        );
        server.request_checkpoint();
        settle(&mut server, &mut sessions, &mut rx).await;
        task.abort();
        let (restart, mut gate, _authority) = start(3, false);
        let loaded = open(
            SharedBackend::new(backend.clone()),
            &restart,
            &mut gate,
            &Fence::new(backend.clone()),
        )
        .await
        .unwrap()
        .loaded;
        assert!(
            loaded.records.is_empty(),
            "restart must load the published checkpoint without WAL"
        );
        assert!(loaded.state.inodes.len() > 1);
        assert!(
            loaded
                .sessions
                .records
                .iter()
                .all(|r| r.lifecycle == SessionLifecycle::Closed)
        );
    }

    #[tokio::test]
    async fn failed_real_append_discards_reply_and_stops_engine_service() {
        let backend = MemoryBackend::default();
        let (mut server, mut sessions, mut rx, task, _authority) = running(backend.clone()).await;
        let link = Link::default();
        server.handle_session(
            &mut sessions,
            42,
            Box::new(link.clone()),
            proto::MClientSession::new(proto::SessionOp::REQUEST_OPEN, 0),
            vec![],
        );
        settle(&mut server, &mut sessions, &mut rx).await;
        link.0.lock().unwrap().clear();
        backend.memory.lock().unwrap().fail_write = Some("rmds.wal.0.0".into());
        let mut request = proto::MClientRequest::new(1, proto::MdsOp::MKDIR);
        request.path = proto::FilePath::new(1, "failed");
        server.handle(&mut sessions, 42, proto::ClientMessage::Request(request));
        let failed = event(&mut rx).await;
        assert!(matches!(failed.kind, EventKind::Failed(StoreError::Io)));
        server.on_storage_event(
            &mut sessions,
            failed.owner.unwrap(),
            failed.operation,
            failed.kind,
        );
        assert!(server.fatal_error().is_some());
        assert!(link.0.lock().unwrap().is_empty());
        server.pump(&mut sessions, 32);
        assert!(!server.has_work());
        assert!(link.0.lock().unwrap().is_empty());
        task.abort();
    }

    #[tokio::test]
    async fn paused_normal_queue_does_not_spin_and_nonempty_restart_holds_gather() {
        let backend = MemoryBackend::default();
        let (mut server, mut sessions, mut rx, task, _authority) = running(backend.clone()).await;
        let link = Link::default();
        server.handle_session(
            &mut sessions,
            42,
            Box::new(link),
            proto::MClientSession::new(proto::SessionOp::REQUEST_OPEN, 0),
            vec![],
        );
        settle(&mut server, &mut sessions, &mut rx).await;
        server.pause_data_work(true);
        let mut request = proto::MClientRequest::new(1, proto::MdsOp::MKDIR);
        request.path = proto::FilePath::new(1, "paused");
        server.handle(&mut sessions, 42, proto::ClientMessage::Request(request));
        assert!(!server.has_work());
        server.pause_data_work(false);
        assert!(server.has_work());
        settle(&mut server, &mut sessions, &mut rx).await;
        task.abort();
        let (restart, mut gate, _authority) = start(3, false);
        let loaded = open(
            SharedBackend::new(backend.clone()),
            &restart,
            &mut gate,
            &Fence::new(backend.clone()),
        )
        .await
        .unwrap()
        .loaded;
        let (tx, mut commands) = mpsc::channel(16);
        let mut restored = crate::server::Server::from_loaded(
            "a".into(),
            1,
            1,
            loaded,
            EngineConfig::default(),
            &Limits::default(),
            tx,
            1,
            16,
            Duration::from_secs(30),
            false,
        )
        .unwrap();
        let mut sessions = crate::session::SessionMap::default();
        restored.pump(&mut sessions, 32);
        let command = commands.recv().await.unwrap();
        restored.on_storage_event(
            &mut sessions,
            command.owner,
            command.operation,
            EventKind::InitialTrimmed(1),
        );
        assert_eq!(restored.gather_len(), 1);
        assert!(!restored.try_finish_recovery(&mut sessions));
        assert!(!restored.recovered());
    }

    #[tokio::test]
    async fn commit_completion_wakes_queued_work_without_new_client_input() {
        let backend = MemoryBackend::default();
        let (mut server, mut sessions, mut rx, task, _authority) = running(backend).await;
        let link = Link::default();
        server.handle_session(
            &mut sessions,
            42,
            Box::new(link.clone()),
            proto::MClientSession::new(proto::SessionOp::REQUEST_OPEN, 0),
            vec![],
        );
        settle(&mut server, &mut sessions, &mut rx).await;
        link.0.lock().unwrap().clear();
        for tid in 1..=2 {
            let mut request = proto::MClientRequest::new(tid, proto::MdsOp::MKDIR);
            request.path = proto::FilePath::new(1, format!("directory{tid}"));
            request.head.flags = proto::request::request_flags::WANT_DENTRY;
            server.handle(&mut sessions, 42, proto::ClientMessage::Request(request));
        }
        assert!(link.0.lock().unwrap().is_empty());
        apply(&mut server, &mut sessions, event(&mut rx).await);
        assert!(
            server.pending_storage() > 0,
            "completion must schedule the next admitted record"
        );
        settle(&mut server, &mut sessions, &mut rx).await;
        assert_eq!(
            link.0
                .lock()
                .unwrap()
                .iter()
                .filter(|raw| raw.msg_type == proto::msg_type::CLIENT_REPLY)
                .count(),
            2
        );
        task.abort();
    }

    #[tokio::test]
    async fn g3_real_worker_persists_attachment_union_before_production_reconnect_dispatch() {
        use denc::Message;
        #[derive(Clone)]
        struct Reattached(Link);
        impl crate::session::ClientLink for Reattached {
            fn connection_id(&self) -> u64 {
                9001
            }
            fn send_raw(&self, raw: denc::RawMessage) -> bool {
                self.0.send_raw(raw)
            }
            fn features(&self) -> u64 {
                self.0.features()
            }
            fn peer_addr(&self) -> denc::EntityAddr {
                denc::EntityAddr {
                    nonce: 43,
                    ..self.0.peer_addr()
                }
            }
            fn authenticated_identity(&self) -> Option<(String, Bytes)> {
                Some((
                    "client.42".into(),
                    Bytes::from_static(b"fresh verified context"),
                ))
            }
        }
        use crate::session::ClientLink;
        let backend = MemoryBackend::default();
        let (mut old, mut old_sessions, mut old_rx, old_task, _old_authority) =
            running(backend.clone()).await;
        let old_link = Link::default();
        old.handle_session(
            &mut old_sessions,
            42,
            Box::new(old_link.clone()),
            proto::MClientSession::new(proto::SessionOp::REQUEST_OPEN, 0),
            vec![],
        );
        settle(&mut old, &mut old_sessions, &mut old_rx).await;
        let mut request = proto::MClientRequest::new(1, proto::MdsOp::MKDIR);
        request.path = proto::FilePath::new(1, "kept");
        old.handle(
            &mut old_sessions,
            42,
            proto::ClientMessage::Request(request),
        );
        settle(&mut old, &mut old_sessions, &mut old_rx).await;
        {
            let replies = old_link.0.lock().unwrap();
            assert!(
                replies
                    .iter()
                    .filter(|raw| raw.msg_type == proto::msg_type::CLIENT_REPLY)
                    .any(|raw| {
                        let reply = proto::MClientReply::from_raw(raw.clone()).unwrap();
                        reply.tid == 1 && reply.result == 0
                    }),
                "setup must execute the production E2 release marker and commit mkdir"
            );
        }
        assert!(
            old.checkpoint_for_test()
                .unwrap()
                .sessions
                .iter()
                .any(|session| session
                    .completed_requests
                    .iter()
                    .any(|request| request.tid == 1 && request.result == 0))
        );
        old_task.abort();
        let (start, gate, _authority) = start(3, false);
        let identity = start.identity.clone();
        let limits = start.limits.clone();
        let (tx, commands) = mpsc::channel(16);
        let (events, mut rx) = mpsc::channel(64);
        let task = tokio::spawn(worker(
            backend.clone(),
            start,
            gate,
            Fence::new(backend.clone()),
            commands,
            events,
        ));
        let loaded = match event(&mut rx).await.kind {
            EventKind::Loaded(loaded) => *loaded,
            _ => panic!("restart failed"),
        };
        let key = loaded.sessions.records[0].key;
        let mut server = crate::server::Server::from_loaded(
            "a".into(),
            2,
            1,
            loaded,
            EngineConfig::default(),
            &limits,
            tx,
            1,
            16,
            Duration::from_secs(30),
            false,
        )
        .unwrap();
        let mut sessions = crate::session::SessionMap::default();
        settle(&mut server, &mut sessions, &mut rx).await;
        server.confirm_reconnect(std::time::Instant::now(), Duration::from_secs(45));
        let link = Reattached(Link::default());
        let msg = proto::MClientReconnect::default();
        crate::daemon::dispatch_client_raw(
            &mut server,
            &mut sessions,
            42,
            Box::new(link.clone()),
            vec![],
            msg.to_raw(denc::features::ALL),
        );
        assert!(sessions.get(42).is_none());
        assert!(link.0.0.lock().unwrap().is_empty());
        let opened = event(&mut rx).await;
        assert!(matches!(&opened.kind, EventKind::Opened(row) if row.key == key));
        let repository = SessionRepository::new(backend, identity, 0, SESSION_LIMIT).unwrap();
        let control = repository.inspect_sessions().await.unwrap();
        let durable = repository
            .load_sessions(&AcquiredSessions { control })
            .await
            .unwrap();
        let row = durable.records.iter().find(|r| r.key == key).unwrap();
        assert_eq!(row.identity.peer_addresses.0.len(), 2);
        assert_eq!(
            row.identity.authorization_context,
            Bytes::from_static(b"fresh verified context")
        );
        assert_eq!(
            server.gather_len(),
            1,
            "durable write alone is not an applied completion"
        );
        apply(&mut server, &mut sessions, opened);
        assert_eq!(server.gather_len(), 0);
        assert_eq!(sessions.get(42).unwrap().addr, link.peer_addr());
        assert!(
            link.0.0.lock().unwrap().is_empty(),
            "collection must not publish OPEN or grants"
        );
        assert!(!server.try_finish_recovery(&mut sessions));
        task.abort();
    }

    /// A worker and server in directory-object mode for `incarnation`.
    /// With `reconnecting`, open sessions remain and recovery is left
    /// waiting for their clients.
    async fn running_objects(
        backend: MemoryBackend,
        incarnation: u64,
        reconnecting: bool,
    ) -> (
        crate::server::Server,
        crate::session::SessionMap,
        mpsc::Receiver<Event>,
        tokio::task::JoinHandle<()>,
        watch::Sender<Authority>,
        (bool, usize, EngineCheckpoint),
    ) {
        let (mut start, gate, authority) = start(incarnation, false);
        start.limits.checkpoint_keep = 2;
        start.directory_objects = true;
        let limits = start.limits.clone();
        let (tx, commands) = mpsc::channel(16);
        let (events, mut rx) = mpsc::channel(64);
        let task = tokio::spawn(worker(
            backend.clone(),
            start,
            gate,
            Fence::new(backend),
            commands,
            events,
        ));
        let loaded = match event(&mut rx).await.kind {
            EventKind::Loaded(loaded) => loaded,
            EventKind::Failed(error) => panic!("load failed: {error:?}"),
            _ => panic!("unexpected event"),
        };
        let facts = (
            loaded.checkpoint.is_objects(),
            loaded.records.len(),
            loaded.state.clone(),
        );
        let mut server = crate::server::Server::from_loaded(
            "a".into(),
            1,
            1,
            *loaded,
            EngineConfig::default(),
            &limits,
            tx,
            1,
            1 << 20,
            Duration::from_secs(3600),
            true,
        )
        .unwrap();
        let mut sessions = crate::session::SessionMap::default();
        if !reconnecting {
            settle(&mut server, &mut sessions, &mut rx).await;
            assert!(!server.try_finish_recovery(&mut sessions));
            settle(&mut server, &mut sessions, &mut rx).await;
            assert!(server.try_finish_recovery(&mut sessions));
            server.pause_data_work(false);
            settle(&mut server, &mut sessions, &mut rx).await;
        }
        (server, sessions, rx, task, authority, facts)
    }

    fn mkdirs(
        server: &mut crate::server::Server,
        sessions: &mut crate::session::SessionMap,
        client: u64,
        tids: std::ops::Range<u64>,
    ) {
        for tid in tids {
            let mut request = proto::MClientRequest::new(tid, proto::MdsOp::MKDIR);
            request.path = proto::FilePath::new(1, format!("directory{tid}"));
            request.head.oldest_client_tid = tid;
            server.handle(sessions, client, proto::ClientMessage::Request(request));
        }
    }

    /// Run the shard 1 worker as `incarnation` until it reports its load.
    async fn shard_one(
        backend: &MemoryBackend,
        incarnation: u64,
    ) -> (
        Result<Box<ShardLoaded>, StoreError>,
        mpsc::Sender<Command>,
        mpsc::Receiver<Event>,
        tokio::task::JoinHandle<()>,
        watch::Sender<Authority>,
    ) {
        let (start, gate, authority) = start(incarnation, false);
        let (tx, commands) = mpsc::channel(16);
        let (events, mut rx) = mpsc::channel(16);
        let task = tokio::spawn(shard_worker(
            backend.clone(),
            start,
            1,
            gate,
            Fence::new(backend.clone()),
            commands,
            events,
        ));
        let first = event(&mut rx).await;
        assert_eq!(first.shard, 1);
        let loaded = match first.kind {
            EventKind::ShardLoaded(loaded) => Ok(loaded),
            EventKind::Failed(error) => Err(error),
            _ => panic!("unexpected first shard event"),
        };
        (loaded, tx, rx, task, authority)
    }

    #[tokio::test]
    async fn shard_workers_create_take_over_and_reload_their_own_stream() {
        let backend = MemoryBackend::default();
        let (seed, gate, _seed_authority) = start(1, true);
        seed_only(&backend, seed, gate).await;
        let shard_zero: Vec<(String, Vec<u8>)> = {
            let memory = backend.memory.lock().unwrap();
            memory
                .objects
                .iter()
                .map(|(k, v)| (k.clone(), format!("{v:?}").into_bytes()))
                .collect()
        };

        // The first start creates the stream, empty, at shard epoch 1.
        let (loaded, tx, mut rx, task, _authority) = shard_one(&backend, 2).await;
        let loaded = loaded.expect("create shard 1");
        assert_eq!((loaded.owner.shard_epoch, loaded.owner.gid), (1, 2));
        assert_eq!(loaded.tail, 0);
        assert!(loaded.state.inodes.is_empty());
        let owner = loaded.owner;
        let body =
            store::record::encode_record(&JournalRecord::new(engine::journal::RecordKind::Create));
        for (operation, kind) in [
            (
                1,
                CommandKind::Append {
                    seq: 1,
                    body: body.clone(),
                },
            ),
            (
                2,
                CommandKind::AppendBatch {
                    first: 2,
                    bodies: vec![body.clone(), body],
                },
            ),
            (3, CommandKind::Flush),
        ] {
            tx.send(Command {
                owner,
                operation,
                kind,
            })
            .await
            .unwrap();
            let got = event(&mut rx).await;
            assert_eq!((got.shard, got.operation), (1, operation));
            match got.kind {
                EventKind::Committed(seq) => assert!(seq == 1 || seq == 3),
                EventKind::Checkpoint(d) => {
                    assert_eq!(d, CheckpointDescriptor::shard_objects(1, 2, 3))
                }
                _ => panic!("shard 1 command {operation} failed"),
            }
        }
        // Session table commands belong to shard 0.
        let key = SessionKey {
            client: 9,
            incarnation: 1,
        };
        tx.send(Command {
            owner,
            operation: 4,
            kind: CommandKind::Closing(key),
        })
        .await
        .unwrap();
        assert!(matches!(
            event(&mut rx).await.kind,
            EventKind::Failed(StoreError::WrongFormat)
        ));
        task.await.unwrap();

        // A later incarnation fences the writer and takes the stream over.
        let (loaded, _tx, _rx, _task, _authority) = shard_one(&backend, 3).await;
        let loaded = loaded.expect("take over shard 1");
        assert_eq!((loaded.owner.shard_epoch, loaded.owner.gid), (2, 3));
        assert_eq!(loaded.tail, 3);
        assert_eq!(
            loaded.checkpoint,
            CheckpointDescriptor::shard_objects(1, 2, 3)
        );

        // The writer that lost the stream cannot create it again.
        let (stale, _tx, _rx, _task, _authority) = shard_one(&backend, 2).await;
        assert!(
            matches!(stale, Err(StoreError::Fenced)),
            "a fenced writer reopened shard 1: {:?}",
            stale.as_ref().err()
        );

        // Shard 0 objects did not change.
        let memory = backend.memory.lock().unwrap();
        for (name, value) in &shard_zero {
            let now = format!("{:?}", memory.objects[name]).into_bytes();
            assert!(&now == value, "shard 1 changed {name}");
        }
    }

    #[tokio::test]
    async fn directory_objects_convert_flush_and_restart_without_images() {
        let backend = MemoryBackend::default();
        let (seed, gate, _seed_authority) = start(1, true);
        seed_only(&backend, seed, gate).await;
        // Conversion runs as the first checkpoint after startup.
        let (mut server, mut sessions, mut rx, task, _authority, first) =
            running_objects(backend.clone(), 2, false).await;
        assert!(!first.0);
        let names = |backend: &MemoryBackend| -> Vec<String> {
            backend
                .memory
                .lock()
                .unwrap()
                .objects
                .keys()
                .cloned()
                .collect()
        };
        assert!(
            names(&backend).contains(&"rmds.meta.0".to_string()),
            "{:?}",
            names(&backend)
        );

        let link = Link::default();
        server.handle_session(
            &mut sessions,
            42,
            Box::new(link.clone()),
            proto::MClientSession::new(proto::SessionOp::REQUEST_OPEN, 0),
            vec![],
        );
        settle(&mut server, &mut sessions, &mut rx).await;
        mkdirs(&mut server, &mut sessions, 42, 1..6);
        settle(&mut server, &mut sessions, &mut rx).await;
        server.request_checkpoint();
        settle(&mut server, &mut sessions, &mut rx).await;
        {
            let memory = backend.memory.lock().unwrap();
            let root = &memory.objects["rmds.dir.1"];
            assert_eq!(root.values.len(), 5, "flushed root entries");
            // Full images other than the bootstrap seed are gone.
            let images = memory
                .objects
                .keys()
                .filter(|n| n.starts_with("rmds.checkpoint.0.") && !n.contains(".1."))
                .count();
            assert_eq!(images, 0, "{:?}", memory.objects.keys().collect::<Vec<_>>());
        }
        // These stay in the WAL only.
        mkdirs(&mut server, &mut sessions, 42, 6..9);
        settle(&mut server, &mut sessions, &mut rx).await;
        let replies = link
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|raw| raw.msg_type == proto::msg_type::CLIENT_REPLY)
            .count();
        assert_eq!(replies, 8);
        task.abort();
        let _ = task.await;

        // The next owner loads the objects and folds the WAL tail.
        let (_server, _sessions, _rx, task, _authority, second) =
            running_objects(backend.clone(), 3, true).await;
        let (objects, records, state) = second;
        assert!(objects);
        assert_eq!(records, 0);
        let restored = engine::Engine::restore(
            EngineConfig::default(),
            engine::MemJournal::at_seq(state.covered_seq, false),
            state,
        )
        .unwrap();
        for tid in 1..9 {
            assert!(
                restored
                    .lookup_name(1, format!("directory{tid}").as_bytes())
                    .is_some(),
                "directory{tid} after restart"
            );
        }
        task.abort();
    }

    #[tokio::test]
    async fn checkpoint_collection_keeps_a_long_run_below_the_generation_cap() {
        let backend = MemoryBackend::default();
        let (mut server, mut sessions, mut rx, task, _authority) =
            running_with_keep(backend.clone(), 2).await;
        let checkpoints = Limits::default().max_checkpoint_generations * 2;
        for _ in 0..checkpoints {
            server.request_checkpoint();
            settle(&mut server, &mut sessions, &mut rx).await;
            assert!(server.fatal_error().is_none());
        }
        let objects = backend
            .memory
            .lock()
            .unwrap()
            .objects
            .keys()
            .filter(|name| name.starts_with("rmds.checkpoint.0."))
            .count();
        // The seed generation, then the published generation and one kept.
        assert!(objects <= 8, "{objects} checkpoint objects remain");
        task.abort();
    }

    #[tokio::test]
    async fn retained_checkpoint_generation_capacity_pauses_without_retry_spin() {
        let backend = MemoryBackend::default();
        let (mut server, mut sessions, mut rx, task, _authority) = running(backend.clone()).await;
        for _ in 0..Limits::default().max_checkpoint_generations {
            server.request_checkpoint();
            settle(&mut server, &mut sessions, &mut rx).await;
        }
        let writes = backend.memory.lock().unwrap().writes;
        server.pump(&mut sessions, 100);
        assert!(!server.has_work());
        assert!(server.fatal_error().is_none());
        assert_eq!(backend.memory.lock().unwrap().writes, writes);
        task.abort();
    }
    #[test]
    fn native_fsmap_identity_matches_real_capture() {
        let bytes = Bytes::from_static(include_bytes!("../../../testdata/maps/fsmap.bin"));
        // fsmap.bin is the encoded FSMap without the MFSMap epoch prefix.
        let mut front = denc::BytesMut::new();
        front.extend_from_slice(&0u32.to_le_bytes());
        front.extend_from_slice(&bytes);
        let filesystems = decode_filesystems(front.freeze()).unwrap();
        assert!(
            filesystems
                .iter()
                .any(|(id, map)| *id == 3 && map.fs_name == "a" && map.metadata_pool == 6)
        );
    }
}
