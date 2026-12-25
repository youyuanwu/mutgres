# Implementation roadmap

[Design overview](README.md) | [Rust workspace architecture](crates.md)

The first milestone is a **single-node database that can commit, restart,
and read the same data through both local and TCP clients**. Run the roles
in one process with one local log. This tests local durability, not replicated
durability or failover. Keep the existing TCP prototype working as the new
interfaces replace it.

## First milestone: local durability and TCP access

Each phase ends with a runnable check. Introduce crates only when there is
code to put in them. Independent components can proceed in parallel once
their listed prerequisites are met.

| Phase | Requires | Deliverable and exit check |
| --- | --- | --- |
| 1. Core contracts | Existing prototype | Introduce typed IDs, `u128` transaction identity, `u64` logical timestamps, operation-specific errors, and validated [configuration](configuration.md). Update the public traits, RPC adapter, examples, and tests together. Round-trip IDs above the old signed range; distinguish duplicate keys from timeouts without parsing strings. |
| 2. Codecs and registries | 1 | Implement [ordered keys](codecs.md), bounded Vercode messages and the first stable codec and RPC IDs. Verify binary key ordering, schema evolution, unsupported versions, and exact frame consumption. |
| 3. Local WAL | 2 | Implement the [wal-db adapter](wal.md) and first logical record IDs. Reopen after an acknowledged flush without graceful shutdown. Check ordered replay, duplicate handling, damaged durable records, and safe truncation. |
| 4. MVCC storage | 2 | Apply committed mutations and replay positions atomically in [Fjall](storage.md). Check point reads against scans across deletes, clears, and restarts. A crash must never advance progress ahead of data. |
| 5. Concurrency | 1 | Implement the [lock manager and optimistic validator](locking.md) over encoded bytes. Exercise missing keys, upgrade contention, cancellation racing with a grant, and two validators writing the same version. |
| 6. Local transaction engine | 3, 4, 5 | Assemble the local timestamp allocator, concurrency controller, and single-group commit path. Inject failure before and after the durable decision. Verify aborted data stays invisible, replay is idempotent, and timestamps are never reused after restart. |
| 7. Embedded dictionaries | 6 | Add the local catalog, named dictionaries, and typed provider. In both concurrency modes test read-your-writes, atomic cross-dictionary commits, version checks, and preservation of pre-clear snapshots. |
| 8. TCP parity | 7 | Connect the byte-oriented RPC adapter to the local provider. Run the same dictionary contract tests over TCP, then verify pooling, byte-bounded scans, and [lost commit response recovery](connections.md#recovery-token). |

Before declaring the milestone complete, reopen the database with a new
process and no surviving in-memory state. Verify a committed cross-dictionary
update through both access paths, and confirm that retrying status lookup
does not apply the mutation again.

## Second milestone: bounded storage

After local recovery works, implement [vacuum](vacuum.md), snapshot pins,
and checkpoint publication. Hold a snapshot across a generation switch and
vacuum; verify it remains readable until released. Restore a verified checkpoint
plus the retained WAL into an empty store. Do not enable automatic WAL prefix
removal until that restore path also preserves unresolved prepares and retained
transaction outcomes.

## Third milestone: distributed correctness

Start from the local engine and reuse its operation contracts. Settle each
failure protocol before relying on it in a deployment.

1. **Replication and external management.** Implement synchronous streaming
   and safe promotion for one fixed three-replica group. Test network isolation,
   stale primaries, restart on the same address, and failure during promotion.
   Do not enable membership changes until quorum intersection is established.
2. **Distributed metadata and visibility.** Replicate the catalog, configuration,
   [timestamp reservations](timestamps.md#allocation-and-failover), and GC
   protections. Verify that a lagging replica waits or reroutes rather than
   returning an incomplete snapshot, including after failover.
3. **Sharding and distributed commit.** Route colocated keys to stable shards,
   implement [registered two-phase commit](commit.md), and recover through the
   decision owner. Interrupt the writer at every durable transition. No read
   may see half a transfer or apply a recovered mutation twice.
4. **Online operations.** Verify replica replacement, shard migration, and
   checkpoint recovery under load. Require authenticated, encrypted connections
   before deployment outside trusted networks.

## Validation discipline

Keep each phase buildable with the pinned Rust toolchain. Run targeted tests
for the changed crates, including doctests. At milestone boundaries, check
formatting, workspace tests, and Clippy. Use one Cargo job on constrained
machines. Review `cargo tree` for unintended dependencies: the public API
must not pull in tarpc, and client-only builds must not pull in Fjall or wal-db.
