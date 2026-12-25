# Transaction lifecycle and recovery

[Design overview](README.md) | [Commit paths](distribution.md#commit-paths) | [Client recovery](connections.md#cancellation-and-commit-recovery)

**The writer drives the protocol. The first participating replication group
owns the decision.** A writer can disappear without losing the outcome of a
commit. The decision owner is a stable group, not its current primary, the
metadata service, or the Kubernetes operator.

## Identity and discovery

The writer assigns a globally unique 128-bit transaction ID at begin. It is
independent of the snapshot timestamp, which may not exist yet. A group joins
on the first write, lock or validation intent there. An optimistic
update-intent read enlists its group before returning, even if no write
follows. Enlistment does not reserve the key; validation still does that
at commit. An ordinary snapshot read alone does not enlist a group.

The first group to join becomes the decision owner for the lifetime of the
transaction. The writer returns `(transaction_id, decision_group_id)` as a
**recovery token** with the first successful enlistment response. The client
retains it before requesting commit. A replacement writer can route the token
to the group's current primary without a global transaction directory. Moving
a shard must not change the owner of an existing transaction.

For an [independent clear](connections.md#recoverable-clear), the token
selects the first participant before execution. That group participates
as decision owner even if it now holds no affected shard. Include it in
registration, prepare and resolution whenever there are other participants.
Its durable work is the request binding and outcome, not a data mutation.

An empty or snapshot-only transaction with **zero participants** has no
mutation, lock or validation to decide. Finish it by releasing its snapshot
and session resources, without a WAL decision, commit timestamp or recovery
token. Return `Commit::ReadOnly { transaction_id }` on success. An enlisted
transaction, even one with only locks or validation intents, follows the
normal decision path and returns `Commit::Committed { transaction_id, commit_ts }`
on success.

## Decision and participant states

The authoritative outcome and each participant's local progress are separate.
`Active` starts in writer memory. For a distributed transaction, `Preparing`
starts when the owner durably registers the frozen participant list. There
is no implicit commit: even unanimous prepare votes are not a final decision.

```mermaid
stateDiagram-v2
    [*] --> Active
    Active --> Preparing: Durable registration
    Active --> Committing: Single-group handoff
    Committing --> Committed: Durable decision
    Committing --> Aborted: Commit excluded and abort confirmed
    Active --> Aborted: Abort before commit
    Preparing --> Committed: All prepared and decision durable
    Preparing --> Aborted: Durable abort by owner
    Committed --> [*]
    Aborted --> [*]
```

Each participant in [two-phase commit](distribution.md#multiple-replication-groups)
tracks its own state, including the owner when it also holds mutations:

```mermaid
stateDiagram-v2
    [*] --> Active
    Active --> Prepared: Quorum-durable prepare
    Active --> Aborted: Reject prepare or receive abort
    Prepared --> Committed: Record owner commit
    Prepared --> Aborted: Record owner abort
    Committed --> Applied: Materialize versions
    Applied --> [*]
    Aborted --> [*]
```

A prepared participant persists its mutations, owner reference, minimum
commit timestamp, and the [locks, barriers, or reservations needed after restart](locking.md#restart-and-promotion). It
cannot expose the data or release those reservations until it resolves the
decision. Recording a commit and applying it to [local storage](storage.md)
are separate steps. A participant that has not caught up must respect the
[safe-read barrier](timestamps.md#safe-reads).

## Commit handoff

For a single group, serialize the transition from `Active` to `Committing`
with abort, expiry and disconnect cleanup in the primary's transaction
registry **before** submitting a decision to the WAL. If abort wins, reject
the commit. If handoff wins, the group owns completion independently of the
session. Keep locks, validation reservations and generation barriers until
the outcome is established. Do not hold registry latches across I/O.

`Committing` is an internal execution state, not a second durable prepare.
While live it maps to pending `Active` status for lookup, never permission
to abort. A sync error, timeout or lost reply does not prove abort. Stop
conflicting work and recover [authoritative history](wal.md#recovery-and-retention)
when durability is uncertain. Honor any recovered commit. Only confirm abort
after excluding a surviving decision and fencing late submissions; persist
the abort before reporting it to status callers. If proof is unavailable,
report `Unknown`. For distributed work, protect the registration handoff
likewise until the owner can establish whether registration took effect.

## Recovery protocol

The writer heartbeats the owner during distributed commit. The owner tracks
a **coordinator epoch** for this transaction, distinct from the replication
group's leadership epoch. Registration, prepare, and decision requests identify
the transaction and coordinator epoch. Repeated requests with identical
contents are idempotent. Reject conflicting payloads, changed participant
lists, stale coordinator requests, and attempts to reverse a final decision.

Log servers run a background resolver for their primary groups. WAL replay,
primary promotion, a conflicting operation, or a client status lookup can
also trigger resolution. No separate recovery service is required.

| Observation | Action |
| --- | --- |
| Writer lost before distributed registration | No prepare was allowed. Discard transient work and release abandoned locks only after excluding pending registration and stale requests. |
| Owner reports `Preparing` with a live writer | Wait for the writer. Do not independently decide the outcome. |
| Heartbeats expire during prepare | Ask the owner to fence the old coordinator and resolve the transaction, even if every participant prepared. |
| Owner reports `Committed(commit_ts)` | Durably resolve each participant at that same timestamp and finish applying its mutations. |
| Owner reports `Aborted` | Durably resolve the abort, discard staged mutations, and release reservations. |
| Owner unavailable or record missing | Verify authoritative history and retention. Keep prepared work in doubt and report `Unknown` if no outcome can be proven. |

**After prepare, a timeout triggers recovery, not rollback.** The owner serializes recovery
against normal commit. It must recover the authoritative WAL history and
honor any durable decision first. If the registered transaction is still
undecided, the owner can durably fence the old coordinator and record abort
as one conditional transition. If a commit won the race, recovery must finish
that commit instead. Participants accept a final outcome only from the owner
or verifiable evidence of its durable decision, never a writer's assertion.

For example, if the writer dies after the debit and credit both prepare, a
fenced recovery abort is still possible. If the owner committed at version
110 before the writer died, both sides must commit at 110 even if the credit
group never received the original notification.

## Retention and validation

Keep the outcome queryable until every participant has durably resolved it,
the client recovery window has elapsed, and delayed requests can no longer
recreate the transaction. The window length and mechanism for rejecting
expired IDs remain open. Decision retention, MVCC version collection, and
[WAL truncation](wal.md#recovery-and-retention) have different safety conditions.

Test writer loss before and after registration, partial and unanimous prepare,
lost commit responses, and failover during resolution. Race delayed commit
requests against recovery aborts. Verify that all participants converge on
one decision, no mutation is applied twice, and no snapshot sees half a transfer.

## Design influences

The protocol combines [TiKV's primary-lock lookup](https://github.com/pingcap/tidb-dev-guide/blob/master/src/understand-tidb/transaction-on-tikv.md)
with MongoDB's [durable participant registration](https://github.com/mongodb/mongo/blob/master/src/mongo/db/s/transaction_coordinator.cpp)
and [recovery token](https://specifications.readthedocs.io/en/latest/transactions/transactions/).
The extra registration round simplifies recovery. Defer
[parallel commits](https://www.cockroachlabs.com/blog/parallel-commits/),
which require proving an outcome from outstanding writes.
