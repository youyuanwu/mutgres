# External management and failover

[Design overview](README.md) | [Distributed architecture](distribution.md)

**Mutgres requires an external authority to elect primaries.** On Kubernetes
that authority is the Mutgres operator, following the separation between
operator-managed failover and database replication used by
[CloudNativePG](https://cloudnative-pg.io/docs/1.31/failover/). Mutgres does
not run an internal election or embed Raft. The operator is not a transaction
coordinator and does not participate in individual commits.

## Responsibilities

| Component | Owns |
| --- | --- |
| External manager | Desired membership and zone placement, health monitoring, switchovers, failover, and the authoritative primary assignment for each replication group |
| Mutgres replicas | Persisted leadership epochs, fencing, synchronous replication, durable progress reports, recovery, and rejection of unsafe promotions |
| Metadata service | Dictionary catalog, configuration, shard routing, and timestamp allocation; publishes routes reflecting active primary assignments |
| Writers | Client sessions, transaction coordination, and refreshing stale routes; all healthy writers may accept sessions |

The operator uses Kubernetes-backed coordination to serialize management
decisions. Electing the active operator instance is separate from selecting
the primary of each log or metadata replication group. A Kubernetes
[Lease](https://kubernetes.io/docs/concepts/architecture/leases/) can coordinate
operator instances, but lease expiry alone cannot stop a former database
primary from serving requests.

## Management contract

Keep Kubernetes types out of the database engine. The external manager reads
replica status and issues versioned, idempotent management commands. Mutgres
reports the installed configuration, role, WAL history, durable position, and
recovery readiness. Each assignment identifies the group, membership version,
primary, and monotonically increasing leadership epoch.

The manager must durably serialize assignments using a strongly consistent
store independent of the Mutgres group it is recovering. Replicas persist the
highest accepted epoch across restarts and reject stale or conflicting
assignments. Every primary activation, including a process restart at the
same address, requires a fresh epoch to [invalidate volatile grants](locking.md#restart-and-promotion).
Replaying a command after an operator restart must not create another primary.

Kubernetes is the first deployment target. A **future non-Kubernetes manager**
can implement the same contract with its own coordination store, failure
detection, and fencing. It is not a second authority running alongside the
operator. There is no fallback to self-promotion when management is unavailable.

## Primary failover

The following example uses a fixed three-replica group. The external manager
chooses the candidate; the replicas enforce the safety checks.

```mermaid
sequenceDiagram
    participant M as External manager
    participant R as Surviving replicas
    participant P as Selected standby
    participant W as Writers
    M->>M: Record failover pending and reserve a new epoch
    M->>R: Fence the old primary for this group
    R-->>M: Persisted epoch and durable WAL history
    M->>M: Verify fencing and select a recoverable history
    M->>P: Install assignment and recover
    P->>R: Establish synchronous replication in the new epoch
    P-->>M: Ready to serve
    M-->>W: Publish new route via metadata service
```

1. **Fence before promotion.** Stop the previous primary or prove that it can
   no longer exercise authority. A quorum that durably rejects its epoch
   prevents further quorum writes in a fixed group. Also fence operations
   that might bypass WAL replication, such as granting locks, serving
   authoritative reads, or issuing timestamps. Removing a service endpoint
   does not invalidate existing connections.
2. **Preserve durable history.** Recover every acknowledged commit, durable
   prepare, and transaction decision. Compare WAL histories, not just numeric
   positions. A high [record index](wal.md#logical-positions-and-physical-offsets)
   on a divergent history is not proof of safety.
   If fencing or recovery cannot be proven, keep the group unavailable.
3. **Restore service.** Rebuild unresolved prepared locks, reservations, and
   dictionary barriers before serving requests. Unrelated work can proceed
   while the resolver contacts the [decision owner](distribution.md#multiple-replication-groups).
   A new metadata primary must [reserve timestamps above the previous durable ceiling](timestamps.md#allocation-and-failover),
   even if the previous primary did not issue every reserved timestamp.
   Activate the new primary only after recovery and quorum readiness.
   A returning former primary rejoins as a standby after reconciling its log.

If the manager or Kubernetes API is unavailable, no new primary or membership
change is authorized. Existing primaries may continue only while they can
prove their authority and satisfy the required replication quorum. Otherwise
they must stop serving operations that require that authority.

## Open protocol decisions

- How will primaries prove current authority for reads, locks, and timestamp
  allocation during a control-plane partition?
- What durable evidence proves a candidate contains the required WAL history
  after an interrupted promotion?
- How will membership changes preserve quorum intersection and prevent
  conflicting old and new configurations from both acknowledging writes?

Test these invariants by isolating the old primary, interrupting the operator
at each transition, replaying stale commands, and reconnecting a former
primary. Verify that no conflicting decisions or duplicate timestamp ranges
are issued and no acknowledged commit is lost.
