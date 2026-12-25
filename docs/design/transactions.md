# Transactions and concurrency

[Design overview](README.md) | [Connections and recovery](connections.md)

A state manager owns named dictionaries. Opening a dictionary resolves its
name to an ID. A transaction belongs to the state manager, not to a dictionary,
so a single commit can atomically update several dictionaries. For example,
adding an order and updating a customer's balance must both succeed or both
roll back.

The writer handling the session coordinates the transaction. Each participating
[replication group primary](distribution.md#roles-and-placement) enforces the database's
concurrency policy for its keys. The [commit path](distribution.md#commit-paths)
depends on the number of participating groups, not the number of dictionaries.
The [transaction lifecycle](commit.md) distinguishes the owner's durable
decision from each participant's progress applying it.
The [locking design](locking.md) separates transaction ownership from
dictionary barriers, catalog changes, snapshot protection, and internal latches.

## Guarantees in both modes

- Reads see the transaction's own writes, including during snapshot scans.
- Allow one operation at a time per transaction. Rust enforces this with an
  exclusive borrow (`&mut`); the server must also enforce it.
- Keep enumeration within the transaction that created it. Subsequent pages
  must use the same snapshot and resume after the last returned key.
- Run user-provided factories on the client, not on the server. A read followed
  by a conditional write must preserve the atomicity of the dictionary operation.
- Treat missing keys, unsuccessful conditional inserts, and comparison
  mismatches as normal `Option` or `bool` results, not transport errors.
- Keep `clear` independent of the caller's transaction. A committed
  [generation switch](mvcc.md#clearing-a-dictionary) preserves older snapshots
  and invalidates writes targeting a retired generation.
- Use the [Service Fabric default](https://learn.microsoft.com/en-us/azure/service-fabric/service-fabric-reliable-services-reliable-collections-guidelines)
  of four seconds for collection operations unless overridden. An operation
  timeout is distinct from an idle session or transaction timeout. It never
  authorizes a prepared participant to roll back independently.

## Database-wide concurrency control

Choose one mode at database creation. **Pessimistic is the default**;
optimistic is an explicit alternative. The proposed creation setting is:

```toml
[database]
concurrency_control = "pessimistic" # or "optimistic"
```

Persist the mode in replicated database metadata. All nodes, sessions, and
dictionaries in that database must use the same mode. A node-local setting
cannot override it. The first version does not mix modes or allow a session
or transaction to change them.

| Operation | Pessimistic | Optimistic |
| --- | --- | --- |
| [Snapshot acquisition](timestamps.md#transaction-versions) | First snapshot operation | Transaction begin |
| Point read or key lookup | Repeatable read with a shared key lock | Read the transaction snapshot |
| Read with `LockMode::Update` | Acquire an update key lock | Include the key in commit validation without reserving it |
| Insert, replace, compare-and-set, or remove | Acquire an exclusive key lock before staging the write | Buffer the write and validate the key at commit |
| Count or enumeration | Consistent snapshot without read locks | Consistent snapshot without read locks |
| Concurrent writes to one key | Wait for the lock or time out | First committer wins; a conflicting transaction aborts |

### Pessimistic locking

Follow [Service Fabric's transaction and lock rules](https://learn.microsoft.com/en-us/azure/service-fabric/service-fabric-reliable-services-reliable-collections-transactions-locks).
Point reads use the current committed version protected by the lock. The first
count, enumeration, or explicit snapshot-version request fixes the snapshot
for subsequent snapshot reads across dictionaries. Hold acquired locks until
commit or abort, including [locks on absent keys](locking.md#key-identity-and-missing-keys).
An update lock can join existing readers but blocks new readers and updaters.
Only one holder at a time may [upgrade](locking.md#queues-upgrades-and-timeouts).

### Optimistic validation

Use snapshot isolation. At commit, check whether any written key or key read
with update intent changed since the snapshot, including an intervening insert
or deletion. Coordinate validation and the commit decision so concurrent
writers cannot both validate against the same old version and commit
conflicting changes. Ordinary snapshot reads do not reserve keys or enter
the validation set. The primary enforces
[validation reservations](locking.md#optimistic-reservations) even while
storage is catching up. This is not serializable isolation.

A successful operation can still be followed by `CommitError::WriteConflict`
at commit. This [operation-specific error](errors.md#rust-api-contracts) means the transaction
aborted, unlike a [lost commit response](connections.md#cancellation-and-commit-recovery).
The caller may retry the entire transaction with a fresh snapshot; the client
must not silently replay a user-supplied `FnOnce` factory.

## Shared MVCC storage

Both modes use the same multi-version concurrency control (MVCC) engine.
[Committed records](mvcc.md#physical-records) contain a shard ID, physical
dictionary ID, framed key, commit timestamp, and value or deletion marker.
The commit timestamp is the
[database-wide version](distribution.md#ordering-and-visibility), not a position
in an individual log. Mutgres manages these versions above the
[Fjall backend](storage.md#storage-boundary). The modes share write sets,
snapshot management, atomic commit, replication, recovery, checkpointing,
and [version garbage collection](vacuum.md). The lock manager and validator differ in
**when** they coordinate competing operations, not in the format of committed
records.

## Future mode changes

A future mode switch should not require rewriting those records. It would
require stopping new transactions, draining or aborting active ones, resolving
prepared transactions, and committing a new configuration epoch. Resume only
when writers enforce the new epoch and reject stale requests. Per-transaction
overrides are deferred until mixed-mode correctness is established.
