# Write-ahead log

[Design overview](README.md) | [Replication groups](distribution.md#roles-and-placement) | [Local storage](storage.md)

**Decision: use [wal-db](https://docs.rs/wal-db/1.9.0/wal_db/) for local WAL
persistence on log servers.** Start with one segmented log on local SSD per
replication group replica. A server hosting several groups keeps a separate
directory for each. This lets groups recover and reclaim space independently,
at the cost of not sharing a single flush across groups.

Set the [segment size](https://docs.rs/wal-db/1.9.0/wal_db/struct.SegmentedStore.html)
when creating a log. Records can span segments. Distinguish the
[logical admission limit](configuration.md#database-defaults) for new records
from the backend ceiling needed to replay historical records.

## Storage boundary

Keep wal-db behind a local interface for append, durable flush, ordered replay,
prefix removal, and suffix repair. The library handles physical record framing,
checksums, segment files, and local synchronization. Mutgres owns the logical
record format, replication, fencing, commit decisions, and retention policy.

The [Fjall journal](storage.md#applying-committed-changes) protects a storage
server's local copy of committed data. It neither replaces the replicated WAL
nor counts toward a log group's durability quorum.

## Logical positions and physical offsets

Mutgres identifies each record by `(group_id, epoch, index)`. The group
identifies the logical log, the epoch identifies the primary assignment
that produced the record, and the index orders entries within that history.
Promotion does not relabel the retained records. A position is not a
[commit timestamp](distribution.md#ordering-and-visibility), and comparing
indexes alone cannot establish that two replicas share a history.

wal-db returns a byte offset called `Lsn`. Treat it as a local seek position,
not a replication identifier. Each replica maps logical positions to its own
offsets. Keep enough information in the records to rebuild this mapping from
the retained log. Replication messages, checkpoints, and storage-server replay
progress use logical positions only.

## Record encoding

Encode each logical record as a [Vercode](serialization.md) envelope with
the following fields in fixed order:

```text
format_version: u16 | record_type: u16 | group_id: u64 | epoch: u64
index: u64 | payload: Vec<u8>
```

The payload is a separate Vercode schema selected by the stable numeric
record type and format version. Mutations carry encoded keys and opaque
versioned values. Replicas forward the original logical record bytes, not
a re-encoding of the fields known to the local binary. wal-db supplies the
outer disk framing and checksums.

Validate the envelope and payload before applying a record. Stop replay on
an unsupported mandatory record, incompatible format, or malformed frame.
Do not advance the applied position past it.

## Logical record types

Transaction records carry the 128-bit transaction ID. Coordinator requests also carry the
[transaction-specific epoch](commit.md#recovery-protocol), independent of the
replication group's leadership epoch.

| Record | Purpose |
| --- | --- |
| `TransactionRegister` | Owner records the frozen participant list, coordinator epoch, and snapshot timestamp if present, before distributed prepare. |
| `TransactionPrepare` | Participant records its owner, mutations, key locks or reservations, dictionary barriers, and minimum commit timestamp. |
| `TransactionCommit` | Owner records the unique commit decision and commit timestamp after all participants prepare. |
| `TransactionAbort` | Owner records a final abort and fences conflicting late requests. |
| `TransactionResolve` | Participant records the owner's decision locally, including the original timestamp for commit. |
| `SingleGroupCommit` | One group records mutations and the commit decision together without registration or prepare. |
| `GenerationSwitch` | A [dictionary clear](mvcc.md#clearing-a-dictionary) records the logical ID and old and new physical IDs as a mutation. Apply it only at the enclosing transaction's commit timestamp. |
| `ResolvedProgress` | Identifies a resolved timestamp and the required WAL history for [safe reads](timestamps.md#safe-reads). |
| `Checkpoint` | Identifies a verified checkpoint and the replay positions it covers. |

Replay must be idempotent. Preserve [prepared protections](locking.md#restart-and-promotion)
in the checkpoint or retained WAL and rebuild them before admitting conflicting
operations. Recording `TransactionResolve` does not imply that a storage
server has applied the mutations to Fjall.

## Durability and acknowledgment

1. The primary assigns logical positions and streams the ordered records to
   standbys. Each replica checks the current fencing epoch and verifies that
   new records extend the expected history.
2. Append the records locally. An append returning an offset is **not** a
   durable acknowledgment. A successful [`sync()`](https://docs.rs/wal-db/1.9.0/wal_db/struct.Wal.html#method.sync)
   can cover several records. Report only the contiguous prefix known to
   have been flushed. On failure, stop acknowledging writes and recover
   before serving the group again.
3. For the initial three-replica configuration, require the primary and at
   least one standby to durably confirm the same history through the required
   position in the current epoch. This establishes group durability, not a
   cross-group commit. A [prepared transaction](distribution.md#multiple-replication-groups)
   remains invisible until its decision is known.

## Recovery and retention

Use [`OpenPolicy::CutUnsynced`](https://docs.rs/wal-db/1.9.0/wal_db/enum.OpenPolicy.html#variant.CutUnsynced)
from the first open of each segmented log. With a valid sync marker, this
policy rejects damage in the synced prefix and allows a damaged unsynced tail
to be cut. The default policy can discard intact records after corruption.
If the marker is missing or invalid, the library can fall back to strict
recovery. A successful open alone does not prove the replica is safe to promote.

Reconcile recovered records with the [authoritative history](management.md#primary-failover).
Never infer a commit from the presence of a locally flushed record. Quiesce
readers, appenders, and flushes for the affected log before either operation:

- **Prefix removal:** Use `truncate_before` only after a verified durable
  checkpoint and retained WAL cover recovery, including unresolved prepares
  and [retained decisions](commit.md#retention-and-validation). A local Fjall
  flush is not sufficient.
- **Suffix repair:** Use `truncate_after` only after fencing the former
  primary and proving the common prefix and the safety of discarding the
  divergent tail. If that proof is unavailable, keep the replica out of
  service rather than guessing from the largest index.

## Validation before production

Test interrupted flushes, damaged segments and sync markers, restart during
truncation, and replica reconciliation across primary changes. Measure durable
append latency and replay throughput with multiple active groups per SSD.
