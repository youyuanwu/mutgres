# Logical timestamps and safe reads

[Design overview](README.md) | [Transactions](transactions.md) | [Replication groups](distribution.md)

**The active metadata primary hosts the timestamp oracle (TSO).** It is an
in-process component with a dedicated `TimestampOracle` interface and RPC
endpoint, not a fifth server role. All writers and replication groups in the
database share one logical version order. The TSO assigns versions; it does
not validate transactions, store mutations, or decide whether to commit.

```mermaid
flowchart TB
    W["Writer servers"] -->|Timestamp RPC| T
    subgraph M["Metadata replication group"]
        T["Zone A: metadata primary with active TSO"]
        B["Zone B: metadata standby"]
        C["Zone C: metadata standby"]
        T -->|Replicate reservation ceiling| B
        T -->|Replicate reservation ceiling| C
    end
    E["External manager"] -.->|Primary assignment and fencing| M
```

Only the active primary issues timestamps. The Kubernetes operator manages
[primary election and fencing](management.md#primary-failover), not individual
allocations. The RPC boundary lets us move the oracle to a dedicated replicated
service later without changing transaction semantics.

## Allocation and failover

Use a monotonically increasing 64-bit logical counter, not wall-clock time.
An allocation returns a fresh version greater than all previously issued
versions and at least the caller's requested minimum. If one request finishes
before another starts, the second receives a higher version, even on another
writer. Clock skew between data centers does not affect this ordering.

The diagram shows the three-replica example. The oracle can batch outstanding
requests. It must not lease independent
ranges to writers: a slow writer could issue an old version after a newer
transaction has already committed.

1. Before using a range, flush a `TimestampReservation` containing the
   allocator epoch and inclusive upper bound to the
   [metadata quorum](configuration.md#replication-factor). In the first
   milestone metadata shares the single local WAL; one durable flush suffices.
   Only the active oracle consumes that range, in memory. Allocations do not
   require a separate durable write per timestamp.
2. If the primary loses authority, stop allocating even if its range is not
   exhausted. Clients must not fall back to local clocks or cached ranges.
3. On restart or promotion, fence the old allocator, recover the highest durable reservation
   ceiling, and durably reserve a new range above it before serving requests.
   If the ceiling was 100,000 but only 65,000 was issued, the replacement
   starts at 100,001 or higher. Gaps are safe; reuse is not.

## Oracle outage and restart

Persist the allocation epoch and inclusive reservation ceiling, not each
increment of the in-memory counter. Even a restart on the same machine must
discard unused allocations. If authority or the ceiling cannot be established,
keep allocation unavailable. Never wrap the counter on exhaustion.
Recover the highest reservation from checkpoint and WAL, not the largest
commit timestamp: even snapshot-only allocations consume versions.

| Work during an oracle outage | Behavior |
| --- | --- |
| New snapshots and writes needing a commit timestamp | Wait up to the operation deadline, then report allocation unavailability. Do not substitute a wall clock. |
| Existing snapshot reads | Continue only while the snapshot remains protected and all relevant replicas can serve it. |
| Locked point reads | Require valid lock authority and a readable protected version; do not bypass fencing. |
| Already durable decisions | Continue resolution and WAL replay without allocating a new commit timestamp. |
| Garbage collection | Freeze boundary advancement during metadata recovery until [snapshot protections](vacuum.md#snapshot-protection) are safe. |

An allocation timeout is not a transaction decision. In particular, a prepared
participant still follows the [recovery protocol](commit.md#recovery-protocol).

## Transaction versions

| Version | When it is assigned | Meaning |
| --- | --- | --- |
| `start_ts` | At begin in optimistic mode; on the first snapshot operation in pessimistic mode | Fixed snapshot for all snapshot reads in the transaction |
| `min_commit_ts` | By each participating group during validation or prepare | Earliest version at which that participant can accept the commit |
| `commit_ts` | After locks or validation reservations are secured and all required prepares succeed | One MVCC version for every mutation if the transaction commits |

The writer requests a commit timestamp strictly above `start_ts` when present
and at least the maximum participant `min_commit_ts`. Bounds must respect
conflicting commits and previously published read barriers. The
[decision owner](distribution.md#commit-paths) records the chosen timestamp
with the durable decision. Allocating a timestamp is not proof of commit.

Pessimistic point reads use the current committed version protected by the
key lock, not a potentially older scan snapshot. Both modes overlay the
transaction's staged changes. Transaction IDs, leadership epochs, and
[WAL positions](wal.md#logical-positions-and-physical-offsets) remain distinct
from MVCC versions.

## Safe reads

A timestamp answers **which version to read**, not **whether a replica has
it**. Track two inclusive bounds for each replication group:

- `resolved_ts`: the primary guarantees that all decisions through this
  version are known and no future commit can appear at or below it.
- `safe_ts`: the storage replica has applied the authoritative history needed
  to serve that version. It cannot exceed the group's `resolved_ts`.

The primary publishes `resolved_ts` together with the group, leadership epoch,
and required logical WAL position. That position must be covered by the
[quorum-durable prefix](wal.md#quorum-durable-position). Before publishing,
the primary must exclude future
commit assignments through that bound and account for all outstanding
reservations and prepares. An unresolved transaction that could commit at 105
prevents resolving through 105, even if a later commit at 110 is already known.
Idle groups advance through periodic or on-demand barriers, not clock ticks.

Storage advances `safe_ts` only after verifying the history and applying the
required contiguous WAL prefix. Each shard involved in a snapshot must serve
the **same** requested version, with `gc_ts <= start_ts <= safe_ts`. The
[GC boundary](vacuum.md#snapshot-protection) protects the lower end of this
interval. Wait or reroute a lagging read; never substitute an older snapshot
for just one shard.

These rules also apply to one replica. In the local engine, serialize
commit timestamp assignment with registration of the pending decision
and snapshot barrier creation. A barrier for `R` must account for every
pending assignment at or below `R`; subsequent assignments must exceed `R`.
Wait for those outcomes and for storage to apply the required WAL prefix
before serving the first page. Do not hold an internal latch while waiting.
Every page uses the same snapshot; a newer applied commit cannot fill a
gap in the resolved history.

For example, a transfer commits at 105. Storage A is safe through 110 and
storage B through 102. A snapshot at 105 can read A, but must wait for B or
use another replica safe through 105. An unrelated group cannot delay this
read. The largest timestamp seen on either server is not a safe-read proof.

This design draws on [TiDB's timestamp oracle](https://docs.pingcap.com/tidb/stable/tso/),
[TiKV's resolved and safe timestamps](https://docs.pingcap.com/tidb/stable/troubleshoot-stale-read/),
and [CockroachDB's closed timestamps](https://docs.cockroachlabs.com/docs/stable/follower-reads).
