# Horizontal scalability across Rust MDS ranks

Status: Design draft. The target is a filesystem that scales across a configurable number of active ranks. Two active ranks are the first test configuration. The single-rank multicore milestone remains first, and this draft assigns no multi-rank implementation work.

## Scope

Deploy Rust MDS daemons on a fresh CephFS filesystem. Use the Rust metadata format and standard monitors, managers, OSDs, and unmodified kernel and libcephfs clients. Existing C++ MDS metadata import is outside the core design. A future converter can use the same fresh-format bootstrap and validation rules.

## Ownership and execution

- A **rank** is a Ceph MDS identity assigned by the monitor. A rank has its own recoverable journal position, session state, and lifecycle jobs. Start with one logical journal per rank. Group commit can batch records without imposing an execution lock on the rank.
- A **shard** is a unit of metadata ownership, initially a subtree. One rank owns a shard at a time. The ownership record binds the shard root, owner rank, and monotonically increasing owner epoch. A tenant subvolume can contain several shards. An inode number never changes with placement.
- Within a rank, workers execute independent metadata transactions across cores. Resolve and authorize the same metadata state that the transaction uses. Validate reads before submission. Publish and acknowledge mutations after durable commit. Keep the ordered journal step short. Preserve per-session output order and capability revocation rules. [Transaction model](transactions.md)

## Scale-out architecture

### Partition the metadata workload

Assign many shards to each rank. Use subtree boundaries as the first placement unit. Assign whole tenant subvolumes when they fit comfortably on one rank. Split a large or hot tenant into additional subtrees while preserving its tenant identity and policy. One rank can serve shards from several tenants.

Each rank caches, executes, and commits operations for its owned shards. A mutation confined to one shard uses that rank's journal and requires no vote from other ranks. Keep rank 0 responsible for the root namespace. After a client finds a subtree's authority, requests inside it go to its owner directly. Root statistics and health aggregation use asynchronous updates outside the normal commit path. Enforce operations that require exact quota or directory state at the boundary where that state is authoritative. Define how ranks reserve or transfer quota headroom when one tenant spans several ranks.

A single hot directory can saturate its owner even when other ranks are idle. Scale distinct names across cores on that rank first. Add distributed directory fragments only if measurements show that a single directory still needs more than one rank. A fragment split must define name routing, consistent directory enumeration, and recovery before it becomes a placement option.

### Keep ownership lookups local on the hot path

Partition the durable ownership catalog by stable shard ID. Partition the inode index by inode number and map each inode to its stable shard ID. A whole-shard move then changes the shard's ownership record without rewriting every inode entry. Cache both mappings at ranks and validate ownership by epoch before execution. Update the catalog during provisioning and handoff. A cache miss may consult the store. A request inside a known shard does not query the monitor, a central router, or rank 0 for each operation.

Treat an outdated route as a hint. The receiving rank checks authority, refreshes a stale mapping and routes again within a bounded retry budget. Preserve the original client request identity and discard delayed messages from a prior epoch. A missing or ambiguous ownership record stops the affected operation.

### Move load and contain failures

Each rank reports queue depth, CPU, memory, and journal wait by shard. Use static placement for the first tests. Add a placement controller later. It picks a small set of shards to move when sustained pressure exceeds a threshold. Include migration cost, tenant hot spots, and failure domains in the placement decision. Rate-limit moves and require a minimum interval before moving a shard again.

Apply per-tenant admission and cache budgets on each rank. Bound concurrent lifecycle work and prioritize the control traffic needed for recovery. A stalled shard must leave unrelated shards runnable. Shared-ancestor lookups, cross-rank transactions, and a shared OSD bottleneck can still couple ranks. Measure those cases separately during failure tests.

## Rank startup and routing

1. Confirm the monitor-assigned filesystem, rank, and daemon incarnation. Before serving, obtain the OSD map barrier that proves fencing of the previous daemon. Acquire rank and shard authority, restore owned metadata and sessions, replay the journal, and complete the required reconnect phases.
2. Persist a versioned ownership map and an inode-to-owner index in the Rust store. Reserve inode number ranges durably and delegate them to each rank. Use the index for handle and inode-only requests. A bare inode number cannot imply its owner from its allocation range.
3. Resolve a path using ownership records at subtree boundaries. Keep the boundary dentry with the parent rank. Define when its cached attributes can support lookup or readdir and when the request must reach the owner. Use standard Ceph routing and forwarding on the client connection. A request that already got a reply must never be forwarded.
4. Bind storage writes and asynchronous completions to the current authority. Guard journal append and checkpoint publication against a stale writer. Before reuse or takeover, fence destructive OSD work as well as metadata writes. A rank losing ownership stops granting capabilities and releasing successful replies for that shard.

The monitor and clients continue to use the Ceph rank model. Keep the private ownership map behind the MDS interface. Determine the exact client-visible authority hints and state transitions with kernel and libcephfs tests before expanding the routing scope.

## First two-rank PoC

Use two active Rust ranks and a standby on a fresh filesystem. Provision two separate tenant subvolumes with static placement. Keep the filesystem root and shared ancestors on rank 0. Bootstrap rank 1 under monitor authority before publishing its subtree assignment. Start clients after assignment so this gate does not require moving existing caps or sessions.

- Mount both subvolumes with restricted credentials. Verify both kernel and libcephfs clients can create, read, write, list, rename within a subvolume, and remove files. Verify path traversal and inode-only lookup route correctly. Confirm OSD permissions are scoped to each tenant's data pool or namespace.
- Show from serving traces and journal activity that both ranks execute their assigned metadata operations concurrently. Exercise the existing cross-subvolume `EXDEV` rule for link and rename.
- Kill one active rank while both workloads run. Confirm the standby can recover that rank on the same pools, preserve acknowledged operations and inode identities, and resume its clients. Measure the serving latency on the other rank during takeover. Repeat with the other rank as the failed rank. Include fully mounted clients so routing and reconnect are part of the proof.
- Test stale ownership, missing ownership records, and restart after partial rank bootstrap. Refuse conflicting authority and avoid creating a second namespace after startup failure.

## After the static PoC

- **Cross-rank rename and link within a tenant.** Define participant discovery, ordered lock acquisition, a durable transaction identity and decision, and recovery when a participant crashes. Each participant records its prepared state. The commit decision is durable before publication. Readers and retries must observe one outcome. Recovery must resolve an uncertain decision before a participant releases conflicting state. [Existing cross-shard design](store.md#7-cross-shard-namespace-after-g3)
- **Live subtree handoff.** Quiesce the affected subtree, transfer state and outstanding obligations, and fence the old authority before publishing a new owner epoch. Specify how Ceph clients receive capability export and import, and how requests in flight retain retry identity. Test crash and restart at each durable step.
- **Placement and operations.** Add automatic balancing and `max_mds` growth and shrink after handoff works. Test manager workflows, pause and drain behavior, tenant resource isolation, and rollback during Rust upgrades. [G6 and release gates](workplan.md#g6--multiple-ranks-and-migration)

## Prove horizontal scalability

Measure a single multicore rank as the baseline. Then run 2, 4, and 8 active ranks with equal worker counts per rank and enough clients and OSD capacity to exercise them. Use the same filesystem format, workload mix, and safe-reply semantics. Qualify both a fixed workload and a workload whose client and shard counts grow with the rank count.

Measure durable operations per second, p99 latency, throughput per rank, journal wait, routing misses and forwards, cross-rank transaction rate, and per-rank CPU and memory. Run disjoint tenant trees, skewed tenant traffic, and a workload that repeatedly touches shared ancestors. State where the throughput curve stops improving and measure the component that limits it. During rank loss or migration, compare unaffected tenants' p99 against their baseline and confirm the acknowledged operation history after recovery.

## Decisions to resolve before implementation

- Where to store the ownership map and what atomic operation publishes an owner epoch and its corresponding routing state.
- How to perform inode-only lookup and subtree traversal during failover, including which cached boundary attributes remain safe to serve.
- How to assign and retire inode ranges and journal streams while preserving restart invariants.
- Which client capability and reconnect state must move at handoff and which state clients can reconstruct by reconnecting.
- Which throughput, latency, and failure-isolation thresholds qualify the single-rank milestone, the two-rank PoC, and the larger rank counts.
