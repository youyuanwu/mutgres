# Implementation roadmap

[Design overview](README.md) | [Rust workspace architecture](crates.md)

The first milestone is a **single-node database that can commit, restart,
and read the same data through both local and TCP clients**. Run the roles
in one process with one local log and [replication factor](configuration.md#replication-factor)
`1`. The sole primary is the whole quorum. This tests local durability, not
failover or survival of disk loss. Keep the existing TCP prototype working
as the new interfaces replace it.

## First milestone: local durability and TCP access

Each phase ends with a runnable check. Introduce crates only when there is
code to put in them. Independent components can proceed in parallel once
their listed prerequisites are met.

| Phase | Requires | Deliverable and exit check |
| --- | --- | --- |
| 1. Core contracts | Existing prototype | Introduce typed IDs, `u128` transaction identity, `u64` logical timestamps, operation-specific errors, [completion variants](commit.md#identity-and-discovery), the [notification extension](crates.md#local-and-remote-access) and validated [configuration](configuration.md). Update traits, RPC adapter, examples and tests together. Round-trip IDs above the old signed range; distinguish duplicate keys from timeouts without parsing strings. |
| 2. Codecs and registries | 1 | Implement [ordered keys](codecs.md), bounded Vercode messages and the first stable codec and RPC IDs. Verify binary key ordering, schema evolution, unsupported versions, and exact frame consumption. |
| 3. Local WAL | 2 | Implement the [wal-db adapter](wal.md) and first logical records, including activation and timestamp reservations. Test [single-replica recovery](wal.md#single-replica-recovery) before, during and after sync. Check intact unsynced records, torn tails, damaged durable records, invalid sync evidence, ordered replay, duplicates and safe truncation. |
| 4. MVCC storage | 2 | Apply committed mutations and replay positions atomically in [Fjall](storage.md). Check point reads against scans across deletes, clears, and restarts. A crash must never advance progress ahead of data. |
| 5. Concurrency | 1 | Implement the [lock manager and optimistic validator](locking.md) over encoded bytes. Exercise missing keys, upgrade contention, cancellation racing with a grant, and two validators writing the same version. |
| 6. Local transaction engine | 3, 4, 5 | Assemble the local timestamp allocator, concurrency controller, single-group commit and [safe-read barriers](timestamps.md#safe-reads). Run the failure schedules below. Verify aborted data stays invisible and replay is idempotent. |
| 7. Embedded dictionaries | 6 | Add the local catalog, named dictionaries, and typed provider. In both concurrency modes test read-your-writes, atomic cross-dictionary commits, version checks, preservation of pre-clear snapshots and [clear deduplication](mvcc.md#clearing-a-dictionary) across restart. |
| 8. TCP parity | 7 | Connect the byte-oriented RPC adapter to the local provider. Run the same dictionary contract tests over TCP, then verify pooling, byte-bounded scans, and [lost response recovery](connections.md#recovery-token) for writes, update-intent-only transactions, snapshot-only completion and clear. |

### Contract and recovery checks

In Phase 1, compile a dictionary consumer without callbacks and expose
the [recoverable clear operations](connections.md#recoverable-clear).
Round-trip a token independently of the client handle. Reject factor zero
and one-member creation without [explicit factor one](configuration.md#standalone-bootstrap).
Verify factors 1 through 5 require 1, 2, 2, 3 and 3 durable members.

Before leaving Phase 6:

- Pause a commit at timestamp 105 before WAL submission. Let an unrelated
  commit at 110 apply. A snapshot at 111 must not return its first page
  until 105 is resolved and all required changes are applied. Check that
  no later page gains a previously missing version.
- Race expiry, abort and disconnect against [commit handoff](commit.md#commit-handoff)
  and flush. Verify no conflicting grant during an uncertain decision.
  Crash on both sides of sync; status and recovered data must agree.
- Issue snapshots above the last commit, then crash. Verify the next
  allocation exceeds the recovered reservation ceiling, including when
  no mutations committed. Reject a concurrent second opener.

In Phases 7 and 8, save a clear token, drop the future after the switch
commits but before the reply, restart, then insert a key. Look up the
outcome and repeat with the saved token. Both must return the first result
without deleting the new key. Reject a different request under the same ID.

In Phase 8, compile the same consumer against both providers. Lose the first
enlistment reply on a pessimistic point read and an optimistic update-intent
read. In both cases reject later writes and commit. Reject tokenless finish
on the server if any participant joined. Verify a successful first enlistment
returns a token, while losing a true zero-participant finish reply needs no
status lookup.

Before declaring the milestone complete, reopen the database with a new
process and no surviving in-memory state. Verify a committed cross-dictionary
update through both access paths, and confirm that retrying status lookup
does not apply the mutation again.

## Second milestone: bounded storage

After local recovery works, implement [vacuum](vacuum.md), snapshot pins,
and checkpoint publication. Hold a snapshot across a generation switch and
vacuum; verify it remains readable until released. Restore a verified checkpoint
plus the retained WAL into an empty store. Do not enable automatic WAL prefix
removal until restore also preserves allocator ceilings, activation epochs,
[GC boundaries and durable protections](vacuum.md#checkpoint-and-restore),
retained transaction outcomes and clear deduplication. Vacuum versions 100
and 180 at `gc_ts = 200`, checkpoint and truncate in a test. After restore,
a read at 150 must fail with `SnapshotTooOld`, not return absence. A read
at 200 must still see version 180. Check that restored protections prevent
further reclamation until released. Never discard an
unresolved prepare or its protections. Repeat the truncation checks when
distributed prepare becomes available.

## Third milestone: distributed correctness

Start from the local engine and reuse its operation contracts. Settle each
failure protocol before relying on it in a deployment.

1. **Replication and external management.** Implement synchronous streaming
   and safe promotion with fixed membership. Exercise even and odd factors,
   including the three-zone example. Verify that a missing primary flush,
   duplicate or stale acknowledgments, and fewer than `Q` durable members
   cannot satisfy quorum. Test network isolation, stale primaries, restart on
   the same address and interrupted promotion. Never shrink quorum on outage.
   With three replicas, leave a trailing record only on standby B and lose
   primary A. Interrupt B's promotion before C flushes the selected history
   through [activation](management.md#primary-failover). Verify no final
   outcome, storage apply or read barrier exposes the unconfirmed record.
   After successful activation, fail B and verify published decisions survive.
   Do not enable membership changes until quorum intersection is established.
2. **Distributed metadata and visibility.** Replicate the catalog, configuration,
   [timestamp reservations](timestamps.md#allocation-and-failover), and GC
   protections. Verify that a lagging replica waits or reroutes rather than
   returning an incomplete snapshot, including after failover.
3. **Sharding and distributed commit.** Route colocated keys to stable shards,
   implement [registered two-phase commit](commit.md), and recover through the
   decision owner. Interrupt the writer at every durable transition. No read
   may see half a transfer or apply a recovered mutation twice.
   With a stale metadata generation hint, clear at 200 and verify that
   snapshots at 199 and 210 use the old and new generations respectively
   on every shard, including a lagging replica that must wait or reroute.
   Before enabling automatic truncation with two-phase commit, checkpoint an
   unresolved prepare, remove its WAL prefix in a test and restore into an
   empty store. Verify conflicting operations remain blocked or are rejected,
   then resolve exactly once. Exercise both commit and abort in both modes.
4. **Online operations.** Verify replica replacement, shard migration, and
   checkpoint recovery under load. Move the only shard from G1 to G2 after
   issuing a clear token naming G1 but before execution. Verify G1 remains
   decision owner and a retry after G1 restarts cannot clear later inserts.
   Require authenticated, encrypted connections
   before deployment outside trusted networks.

## Validation discipline

Keep each phase buildable with the pinned Rust toolchain. Run targeted tests
for the changed crates, including doctests. At milestone boundaries, check
formatting, workspace tests, and Clippy. Use one Cargo job on constrained
machines. Review `cargo tree` for unintended dependencies: the public API
must not pull in tarpc, and client-only builds must not pull in Fjall or wal-db.
