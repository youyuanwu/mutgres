# Local storage

[Design overview](README.md) | [Transactions and concurrency](transactions.md) | [Distributed architecture](distribution.md)

**Decision: use [Fjall](https://docs.rs/fjall/latest/fjall/) as the first
persistent backend on each storage server's local SSD.** Its pure Rust LSM
engine provides ordered byte keys, range scans, atomic batches, and background
compaction. This lets us build and test Mutgres transaction semantics without
first implementing a storage engine from scratch.

## Storage boundary

Mutgres accesses Fjall through a byte-store interface for point reads, ordered
range scans, and durable atomic batches. Keep Fjall types and file formats
out of the public dictionary API, RPC protocol, and replicated log.

| Mutgres owns | Fjall provides |
| --- | --- |
| Key encoding, version selection, and snapshot visibility | Ordered byte storage and consistent local reads |
| Locking, conflict validation, and distributed commit | Atomic local batches across keyspaces in one database |
| Version retention and deletion policy | Physical compaction and block caching |
| Replicated WAL and checkpoint recovery | Local journal and crash recovery |

## Keyspaces

Use one Fjall database per storage server with three shared keyspaces, not a
keyspace per dictionary or shard. Both [concurrency modes](transactions.md#database-wide-concurrency-control)
use the same layout.

| Keyspace | Contents |
| --- | --- |
| `data` | [Committed versions and tombstones](mvcc.md#physical-records) ordered by shard, physical dictionary, user key, and descending commit timestamp |
| `catalog` | Logical dictionary metadata and [generation mappings](distribution.md#generation-authority) materialized from each shard group's WAL |
| `progress` | Applied logical WAL position and history identity for each replication group |

The metadata service owns the logical catalog, not the physical generation
selected for a read. Look up the generation and data at the same version
on a shard replica safe through that version. A local Fjall snapshot can
stabilize a local read across keyspaces, but it does not select a distributed
MVCC timestamp. Mutgres [vacuum](vacuum.md) removes obsolete records before
Fjall compaction can reclaim their space.

## Applying committed changes

The [authoritative WAL](wal.md#durability-and-acknowledgment) establishes
the transaction outcome, including at factor one. Fjall's journal
protects the local copy while a storage server applies that outcome. The
initial implementation accepts the extra local writes; client commits do not
wait for Fjall.

1. Consume a contiguous prefix only through the group's published
   [quorum-durable position](wal.md#quorum-durable-position). Verify the
   history, membership and active epoch; reject stale or divergent progress.
   Never apply a locally available suffix speculatively. Do not expose
   prepared mutations or advance past unresolved work that would be lost on
   restart.
2. Write the committed versions, any catalog changes, and the group's applied
   [logical position](wal.md#logical-positions-and-physical-offsets) in
   [one atomic batch](https://docs.rs/fjall/latest/fjall/struct.OwnedWriteBatch.html)
   in the same Fjall database. Track progress separately for each group and
   its WAL history.
3. Require a durable journal flush (`PersistMode::SyncAll`) before reporting
   durable local progress. On failure, stop applying and recover the last
   persisted position rather than assuming the batch succeeded.

After a crash, reopen Fjall, verify that the recorded positions belong to the
authoritative WAL histories, and replay from the next record in each group.
The atomic batch prevents a crash from leaving a replay position ahead of
the data it covers. A local position alone does not establish a
[safe read version](timestamps.md#safe-reads). The storage server must also
verify the group's resolved timestamp and the WAL history it covers.

## Remote storage

Fjall is not the shared storage layer. The target recovery path after local
disk loss is to restore a verified immutable checkpoint from object storage
and replay retained WAL. Restore the [GC boundary and snapshot protections](vacuum.md#checkpoint-and-restore)
alongside the materialized data. A local journal flush alone never authorizes
replicated WAL truncation. Use [Vercode for checkpoint manifests](serialization.md#format-boundaries).
The checkpoint data file format remains open and need not match Fjall's
on-disk files.
