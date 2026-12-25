# Locking and conflict resolution

[Design overview](README.md) | [Transaction semantics](transactions.md) | [Commit and recovery](commit.md)

**Each replication group primary runs its own concurrency controller inside
the log server.** All writers route conflicting operations on a key to that
primary. A writer's session and a storage server's local MVCC view are not
authoritative for granting locks. There is no separate lock service.

## Component boundaries

```mermaid
flowchart TB
    W["Writer servers"] --> C
    subgraph Primary["Log server: one replication group primary"]
        C["Concurrency controller"] --> B["Dictionary barriers"]
        B --> P["Pessimistic lock manager"]
        B --> O["Optimistic validator"]
        P --> K["Key ownership and reservations"]
        O --> K
        O --> V["Authoritative committed versions"]
        K --> Q["Wait queues"]
        K --> T["Transaction registry"]
        B --> T
        T -->|Prepare and resolve| L["Replicated WAL"]
    end
```

Separate synchronization mechanisms by what they protect and how long they
must live. Do not put all of them in one generic lock table.

| Mechanism | Owner and lifetime | Responsibility |
| --- | --- | --- |
| Transaction locks | Transaction, from point access until commit or abort | Protect logical keys, including missing keys |
| Optimistic reservations | Transaction, from validation through decision | Prevent a conflicting commit between validation and the decision |
| Dictionary barriers | Participating group, held for the protected operation or transaction | Coordinate key access with clear, drop, and generation switches |
| Metadata locks | Metadata primary, during catalog changes | Serialize conflicting schema and placement updates |
| Internal latches | Local execution context, one short critical section | Protect in-memory data structures |
| [Leadership fencing](management.md#primary-failover) | External manager and replicas, per activation | Exclude stale primaries |
| [Snapshot pins](vacuum.md#snapshot-protection) | Metadata service, while history is needed | Prevent premature reclamation, not concurrent writes |

Pessimistic locking and optimistic concurrency control (OCC) use different
policies over the same key ownership and transaction registry infrastructure.
This does not enable mixed [database modes](transactions.md#database-wide-concurrency-control).

## Key identity and missing keys

Within a database, identify a lock by `(shard_id, logical_dictionary_id,
encoded_user_key)`. Compare the complete key bytes, not just a hash. Do not
include the physical generation ID or commit timestamp: versions of one key
must contend on the same resource. Check the expected generation separately.

Acquire the lock **before** checking existence or evaluating a condition,
even when no record exists. For example, if T1 reads absent key `A` with
update intent, T2's insert of `A` waits. If T1 inserts and commits, T2 must
recheck the now-present key before returning from `try_add`. An insert of
`B` is unaffected. No placeholder row or gap lock is needed.

## Pessimistic locking

Use [Service Fabric's asymmetric compatibility rules](https://learn.microsoft.com/en-us/azure/service-fabric/service-fabric-reliable-services-reliable-collections-transactions-locks).
Check the requested mode against **every other holder**. Queue ordering can
delay an otherwise compatible request.

| Requested mode | Shared (S) held | Update (U) held | Exclusive (X) held |
| --- | --- | --- | --- |
| Shared | Grant | Wait | Wait |
| Update | Grant | Wait | Wait |
| Exclusive | Wait | Wait | Wait |

An updater can join existing readers, but once granted it blocks new readers.
Only one updater can hold the key. An exclusive holder is the sole holder.

| Dictionary operation | Key lock |
| --- | --- |
| `try_get_value`, `contains_key` | S by default, U with `LockMode::Update` |
| `add`, `try_add`, `set`, `try_update`, `try_update_version`, `try_remove` | X before [comparing values or versions](codecs.md#conditional-updates) or staging the change |
| `get_or_add` | U for the lookup, convert to X only when inserting |
| `add_or_update` | U for the lookup, convert to X before writing |
| Count and enumeration | None; use a protected snapshot |
| `clear` | No per-key locks; use an exclusive dictionary barrier |

Keep acquired locks until transaction completion, including after `None` or
`false` results. A grant must protect the latest committed version. If storage
is behind, [wait or reroute](timestamps.md#safe-reads) rather than returning
the value that was visible before the lock wait.

## Queues, upgrades, and timeouts

- Queue new owners in FIFO order. Grant a compatible prefix together; new
  readers cannot bypass an earlier waiting writer. Reusing a sufficient lock
  already held by the same transaction never queues or downgrades it.
- Reserve one conversion position per key. An S holder requesting U or X
  claims U if available. For X, wait for all other readers to leave while
  retaining U. Give conversion priority over waiters blocked by the holder
  itself. Never release and reacquire the key to upgrade.
- If another reader already holds U or owns the conversion position, reject
  the competing S holder's upgrade and abort that active transaction. Queuing
  both conversions while each retains S would deadlock. New owners requesting
  U wait normally.
- When the full set is known, acquire in `(group, shard, logical dictionary,
  encoded key)` order, always taking the dictionary barrier before its keys.
  Interactive transactions can still deadlock across keys or groups.
- Use the operation's remaining deadline (four seconds by default). A lock
  timeout is not proof of a deadlock. Remove the waiter, fail the active
  transaction, and coordinate abort and cleanup across its groups. Once
  distributed prepare has started, follow [decision-owner recovery](commit.md#recovery-protocol);
  a participant must not time out a prepared lock independently.

For example, T1 holds S, T2 queues for X, then T1 requests X. Strict FIFO
would put T1 behind the transaction it blocks. Conversion priority lets T1
finish first. Distributed cycle detection and wound-wait are deferred.

## Dictionary barriers

Maintain a separate shared/exclusive barrier per logical dictionary on each
participating group. Pessimistic point operations take shared access before
any key lock and retain it with the transaction. Optimistic writers take
shared access before reserving keys and checking the generation, through
resolution. A transaction already holding shared access reuses it.

A [generation switch](mvcc.md#clearing-a-dictionary) takes exclusive access
across affected groups. Stop admitting new shared holders once the switch
queues, let existing holders finish, and resolve conflicting prepared work.
Check the expected generation after acquiring the barrier. Hold the exclusive
barriers through the atomic decision and local resolution. Snapshot readers
pin their historical generation without blocking the switch.

## Optimistic reservations

Ordinary snapshot reads take no key locks. At validation, reserve the union
of written keys and keys read with update intent. Fail fast on a conflicting
reservation rather than joining a distributed wait. Under the reservation,
check generation and committed versions against the snapshot, including
deletes and reinserts. Equal current values do not prove a key was unchanged.

Validation must include commits not yet applied to Fjall. Use authoritative
group history, not an unchecked storage-server read. Keep reservations until
the outcome is established; a prepared participant releases them only after
durably resolving that outcome.

## Restart and promotion

Every primary activation requires a **fresh leadership epoch**, even after
a restart on the same machine. Bind each grant to its group, epoch, and
transaction. Reject stale grants on subsequent operations, prepare, and
single-group commit. The [coordinator epoch](commit.md#recovery-protocol)
fences an abandoned writer and is independent of this group epoch.

| State before restart | Recovery |
| --- | --- |
| Wait queues and internal latches | Discard. Interrupted requests cannot assume success. |
| Active S, U, X, unprepared barriers and reservations | Invalidate the transaction if it depended on a lost grant. Never silently reacquire on its behalf. |
| [Commit handed off](commit.md#commit-handoff), outcome uncertain | Recover authoritative history and exclude late submissions before allowing conflicting grants. Never treat the lost in-memory state as proof of abort. |
| Unresolved durable prepare | Reconstruct key locks, reservations, and barriers from checkpoint and WAL before admitting conflicting work. |
| Durable final decision | Complete resolution idempotently; do not recreate a finished transaction's locks. |

If one group loses an active grant while others have prepared, it cannot
vote to commit based on that grant. The decision owner coordinates recovery.
Unrelated keys can resume service after fencing, history verification, and
restoration of all outstanding protections. A separate persistent lock
database is not required.

## Rust implementation boundary

Keep the lock table, wait queues, barriers, validator, and transaction registry
in a `mutgres-concurrency` subsystem independent of tarpc, wal-db, Fjall, and
Kubernetes. The log server supplies authoritative versions, persists prepare
and resolution records, and drives recovery.

Partition the lock table into buckets. Use short-lived mutexes to update
holders and waiters; never hold a bucket latch across `.await`, RPC, or disk
I/O. Transaction ownership outlives those critical sections. Track grants
and waiters by transaction for cleanup. Serialize cancellation with grant:
remove a pending request or account for an already granted lock during
transaction cleanup, even if its notification receiver disappeared.

Reclaim empty entries and [bound lock counts and retained key bytes](configuration.md#accounting-and-enforcement)
per transaction. Reject new work under group or node memory pressure rather
than evicting live protections. Defer automatic
lock escalation and range locks; snapshot scans do not promise serializable
predicate protection.
