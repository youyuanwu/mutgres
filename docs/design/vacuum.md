# Vacuum and retention

[Design overview](README.md) | [MVCC layout](mvcc.md) | [Safe reads](timestamps.md#safe-reads)

**Mutgres determines which history is obsolete. Fjall reclaims physical space.**
Fjall sees distinct physical keys for different Mutgres versions, so its
compaction cannot decide which versions a distributed snapshot still needs.

## Snapshot protection

The metadata primary coordinates a monotonic database-wide garbage collection
boundary, `gc_ts`. It is the **oldest snapshot still supported**, inclusive.
It is independent of the [timestamp oracle's reservation ceiling](timestamps.md#allocation-and-failover).

```text
                  gc_ts                      replica safe_ts
                    |                              |
  SnapshotTooOld    |      readable snapshots      |    wait or reroute
```

For each relevant shard, a snapshot at `R` requires `gc_ts <= R <= safe_ts`.
Reject an expired snapshot with `SnapshotTooOld`. If the replica is behind,
wait or reroute without changing `R`. If `safe_ts < gc_ts`, the replica
currently has no supported snapshot to serve.

```mermaid
flowchart TB
    W["Active writer snapshots"] --> M["Metadata GC coordinator"]
    P["Backup, migration and recovery protections"] --> M
    R["Minimum retention policy"] --> M
    M -->|Durably publish gc_ts| V["Storage server vacuum workers"]
    V -->|Remove obsolete physical keys| F["Fjall compaction"]
```

- Serialize snapshot registration with boundary advancement. Pin a snapshot
  before using it, including between pages. If registration loses the race
  with GC, reject the stale version rather than trying to reconstruct it.
- Do not advance past the oldest protected version. Include active transactions,
  historical reads, backups, shard migrations, and recovery work. A time-based
  retention policy needs a conservative mapping from elapsed time to logical
  versions; logical counters are not milliseconds.
- Writers renew snapshot protection with heartbeats. Bound long-running and
  idle transactions, but do not drop a pin solely because a heartbeat is
  late. Fence the holder and drain outstanding reads before releasing it.
- Replicate the boundary before publishing it. After a metadata restart,
  recover the last published boundary before serving snapshots. **Pause
  advancement** until protections are restored or prior holders are safely
  fenced. Never use a jump in
  newly allocated timestamps as evidence that old readers have finished.

### Checkpoint and restore

Persist `GcBoundary` through the [metadata quorum](wal.md#quorum-durable-position)
before authorizing reclamation. Record durable protection creation, changes
and release in `SnapshotProtection` records. In a single-member database
these use the same local WAL. A transient pin omitted from durable state
requires fencing and draining its holder before resuming GC.

The checkpoint manifest includes `gc_ts`, outstanding durable protections
and the metadata replay position covering them. The boundary must cover
all reclamation already reflected in the checkpoint data. Replay subsequent
metadata records in order before admitting snapshots. Never infer a lower
boundary from surviving versions or default a missing boundary to zero.
If the boundary cannot be established, keep snapshot reads and vacuum
unavailable. Retain the WAL until a verified restore can enforce these rules.

## Version reclamation

For each key within a retained generation, keep every version newer than
`gc_ts` and the newest version at or below it (the **anchor**). Vacuum may
remove older versions. For `gc_ts = 125`:

| Versions, newest first | Keep | Remove |
| --- | --- | --- |
| 160, 140, 120, 100, 80 | 160, 140, **120** | 100, 80 |
| 160, delete at 120, 100 | 160, **delete at 120** | 100 |

The anchor answers a read at 125. Keep a tombstone anchor until no older
value can reappear through replay, migration, or restore. Deleting the
tombstone first could resurrect a deleted key.

Apply the same visibility rule to the generation catalog. If a clear commits
at 200, the old generation can be reclaimed once `gc_ts >= 200`, the switch
has been applied locally, and no pending operation or recovery task needs
the old generation. Delete its physical key ranges in bounded batches.
Never delete the shared data keyspace.

MVCC cleanup does not authorize [transaction decision cleanup](commit.md#retention-and-validation),
[WAL truncation](wal.md#recovery-and-retention), or remote checkpoint deletion.
Each has its own recovery conditions.

## Automatic maintenance

Storage servers schedule background vacuum by shard and dictionary. Trigger
work on obsolete version count or ratio, estimated reclaimable bytes,
eligible retired generations, disk pressure, or a maximum maintenance
interval. Throttle concurrent workers and batch sizes to bound foreground
I/O impact. Pressure affects scheduling, never the safe deletion boundary.

Report live keys, historical and obsolete versions, tombstones, estimated
reclaimable bytes, oldest protected timestamp, `gc_ts`, last vacuum time,
and duration. Distinguish logical deletions from bytes actually reclaimed
by compaction.

This combines [TiKV's GC safe point](https://docs.pingcap.com/tidb/stable/garbage-collection-overview/),
[CockroachDB's protected timestamps](https://www.cockroachlabs.com/blog/protected-timestamps-for-less-garbage/),
and [PostgreSQL's workload-driven autovacuum](https://www.postgresql.org/docs/current/routine-vacuuming.html).
Mutgres does not use PostgreSQL heap tuple visibility lists or transaction
ID freezing.
