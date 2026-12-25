# Distributed multi-writer architecture

[Design overview](README.md) | [Transactions and concurrency](transactions.md) | [External management](management.md)

**Each transaction has one coordinating writer, but the writer does not own
the durable decision.** Writers share a dedicated replicated write-ahead log
(WAL) service. Each group of colocated shards maps to a replication group. Independent
groups can commit concurrently without a global commit log.

The first highly available deployment targets one region across three availability zones.
Multi-region writes are out of scope. This is the [target design](README.md#prototype-status),
not the current RPC implementation.

## Roles and placement

| Server role | Responsibilities | Durable state |
| --- | --- | --- |
| Writer | Own sessions, route operations, buffer uncommitted writes, and coordinate commit. | None |
| Log | Host replicas of multiple groups. Each primary grants key locks or validates versions and streams ordered WAL to standbys. | [WAL via wal-db](wal.md), shard generation history, replication history, and fencing epochs on local SSDs |
| Storage | Serve [MVCC reads](mvcc.md), apply committed changes, cache data, run vacuum, and publish checkpoints. | Immutable data and checkpoints in shared object storage |
| Metadata | Manage logical dictionary identity, codec versions, configuration, and shard routing. The primary hosts the [timestamp oracle](timestamps.md) and [GC coordinator](vacuum.md). | Replicated logical catalog, timestamp reservation ceiling, GC boundary, and durable protections |

Use one binary with configurable roles. A single replica can run all four
roles on one machine. The three-zone example below starts with one machine
per zone. Later, scale roles independently. See [node configuration](configuration.md#node-configuration)
for local storage, networking, and resource budgets.

```toml
[node]
roles = ["writer", "log", "storage", "metadata"]

[replication]
factor = 3

[checkpoint]
backend = "object"
```

**Replicate each group, not each writer.** The cluster's
[replication factor](configuration.md#replication-factor) sets one primary
and `N - 1` standbys per group. The primary and `Q - 1` distinct standbys
must [durably flush the same history](wal.md#durability-and-acknowledgment).
At `N = 1` the sole member is the primary; there is no standby or failover.
The number of groups in a transaction determines whether it needs two-phase
commit, independently of the number of replicas in each group.

For `N = 3`, place one member per zone. The [external manager](management.md)
assigns each group's primary and leadership epoch. Log servers can be primary
for some groups and standby for others. The same placement and durability
rules apply to metadata.

```mermaid
flowchart LR
    subgraph ZA["Zone A"]
        A1["Group 1 primary"]
        A2["Group 2 standby"]
    end
    subgraph ZB["Zone B"]
        B1["Group 1 standby"]
        B2["Group 2 primary"]
    end
    subgraph ZC["Zone C"]
        C1["Group 1 standby"]
        C2["Group 2 standby"]
    end
    M["External manager"] -.->|Group 1 assignment| A1
    M -.->|Group 2 assignment| B2
    A1 -->|WAL| B1
    A1 -->|WAL| C1
    B2 -->|WAL| A2
    B2 -->|WAL| C2
```

Adding writers increases execution capacity without moving data or creating
new WAL replicas. It cannot increase a single group's replication throughput.
Distributing primaries and moving shards between groups address that limit.

## Sharding and colocation

Follow [Citus's distribution-key and colocation model](https://docs.citusdata.com/en/stable/sharding/data_modeling.html).
Support unsharded dictionaries and hash-sharded dictionaries. The distribution
key determines placement; the full [encoded key](codecs.md#key-ordering)
identifies and orders entries within each dictionary.

For example, put `customers`, `orders`, and `payments` in the `commerce`
colocation group. Each uses `tenant_id` as its distribution key, even though
the rest of its key differs. Entries for tenant 42 then share one replication group.

```mermaid
flowchart TB
    C["customers: (42, customer_id)"] --> T["Distribution key: tenant 42"]
    O["orders: (42, order_id)"] --> T
    P["payments: (42, payment_id)"] --> T
    T -->|Stable hash and shard map| S7["Commerce shard 7"]
    X["Another tenant"] --> S8["Commerce shard 8"]
    S7 --> G1["Replication group 1"]
    S8 --> G2["Replication group 2"]
    S7 --> R1["Storage placement A"]
    S8 --> R2["Storage placement B"]
```

The metadata service maps hash intervals to stable logical shard IDs and each
shard to a replication group and storage placement. Colocated dictionaries share this
map and move together. Multiple shards can share one replication group. Never hash
modulo the number of running servers. Writers cache versioned placement data;
the client does not need to know the topology.

An ordered scan without a distribution key may span shards. Merge results by
full encoded key at one snapshot, not in hash order. A large tenant can still
overload its shard even when other shards are idle.

### Generation authority

Metadata maps a name to a logical dictionary and a shard to its group.
**The shard group's WAL owns the physical generation history.** Storage
resolves the generation at the requested version from that group's applied
history, under the same [safe-read bound](timestamps.md#safe-reads) as the
data. A metadata cache cannot select a physical ID or override that history.
Migration must transfer retained mappings with the shard before cutover.

A [clear](mvcc.md#clearing-a-dictionary) commits the same switch across
all affected shard groups. Metadata does not join merely to change a
generation. The group named by the clear token always joins first, even
after a move. Use the single-group path only when that owner and all
affected shards belong to one group.

## Commit paths

With no participants, use [snapshot-only completion](commit.md#identity-and-discovery).
The [session's writer](connections.md#session-lifecycle) tracks all groups
whose writes, locks, validation intents or clear request ownership participate.
The [concurrency controller](locking.md)
on each group's log primary is the authority for its keys in both
[database modes](transactions.md#database-wide-concurrency-control):

- **Pessimistic:** Acquire the required lock before a point read or write.
  A storage read must reflect the committed version protected by that lock.
- **Optimistic:** Read a snapshot, then validate writes and update intents
  against the latest committed versions. Reserve validated keys until the
  decision is final so another writer cannot commit a conflicting change.

### One replication group

Updating a customer and adding an order for the same tenant takes the fast
path. Even a transaction touching several shards can use it if all required
coordination belongs to one replication group. The primary synchronously
replicates the mutations and commit decision together. No distributed prepare
phase or call to the external manager is required.

```mermaid
sequenceDiagram
    participant C as Client
    participant W as Writer
    participant T as Metadata primary (TSO)
    participant L as Group primary
    participant R as Standbys
    participant S as Storage
    C->>W: Read and update tenant 42
    alt Pessimistic point read
        W->>L: Acquire lock and obtain read version
        L-->>W: Lock granted with current version
    else Optimistic transaction
        W->>T: Allocate snapshot at begin
        T-->>W: Start timestamp
    end
    W->>S: Read at required version
    S-->>W: Visible value
    W-->>C: Read result and recovery token if first enlistment
    C->>W: Stage customer and order updates
    W-->>C: Updates staged with recovery token if not already issued
    C->>W: Commit with recovery token
    W->>L: Submit mutations and transaction context
    L->>L: Verify locks or validate and reserve keys
    L-->>W: Minimum commit timestamp
    W->>T: Allocate version satisfying the bounds
    T-->>W: Commit timestamp
    W->>L: Commit reserved mutations at this version
    opt N > 1
        L->>R: Stream WAL with current epoch
    end
    L->>L: Flush mutations and commit decision locally
    opt N > 1
        R-->>L: Q minus 1 distinct standbys confirm durable flush
    end
    L->>L: Advance quorum-durable position
    L-->>W: Committed with commit timestamp
    W-->>C: Commit succeeded
    L-->>S: Publish durable prefix for asynchronous apply
```

### Multiple replication groups

Use **explicit two-phase commit** when more than one group participates.
The [first participating group](commit.md#identity-and-discovery) owns the
decision. At commit, the writer freezes the participant list and registers
it with the owner. No participant may prepare until registration is durable
on the owner's quorum. This costs one additional replication round but lets
recovery find every participant even if the writer dies mid-prepare. The
single-group path skips registration and prepare.

```mermaid
sequenceDiagram
    participant C as Client
    participant W as Writer
    participant T as Metadata primary (TSO)
    participant A as Group A (decision owner)
    participant B as Group B
    W-->>C: Recovery token for transaction and group A
    C->>W: Commit transfer with recovery token
    W->>A: Register frozen participant list A and B
    A-->>W: Registration durable on quorum
    par Prepare A
        W->>A: Prepare debit
        A-->>W: Prepared on quorum with minimum commit timestamp
    and Prepare B
        W->>B: Prepare credit
        B-->>W: Prepared on quorum with minimum commit timestamp
    end
    alt All groups prepared
        W->>T: Allocate version satisfying all participant bounds
        T-->>W: Commit timestamp
        W->>A: Submit all prepare votes and one commit timestamp
        A-->>W: Decision durable on quorum
        W-->>C: Commit succeeded
        W->>B: Deliver durable commit decision
        B-->>A: Resolution durable
    else A participant rejects prepare
        W->>A: Record abort
        A-->>W: Abort durable on quorum
        W-->>C: Transaction aborted
        W->>B: Deliver durable abort decision
        B-->>A: Resolution durable
    end
```

The owner accepts commit only for the current coordinator epoch, with durable
prepare votes covering the entire registered set and a timestamp satisfying
all bounds. A writer can acknowledge commit before every participant applies
it, **not** before all prepares and the commit decision are durable. If the
writer disappears, the [log server resolvers](commit.md#recovery-protocol)
complete delivery. A prepare timeout is not a rejection or proof of abort.

## Ordering and visibility

The [timestamp oracle](timestamps.md) runs inside the active metadata primary
behind a dedicated RPC endpoint. It issues globally ordered logical versions
without requiring a global commit log or synchronized writer clocks.

| Identifier | Meaning |
| --- | --- |
| Transaction ID | Globally unique 128-bit identity, independent of the timestamp oracle |
| Coordinator epoch | Per-transaction generation that fences an abandoned writer during recovery |
| Shard ID | Stable logical data partition |
| Replication group ID | Stable identity of the group responsible for assigned shards |
| Leadership epoch | Monotonically increasing primary assignment version within one group |
| [Logical log position](wal.md#logical-positions-and-physical-offsets) | Group ID, originating epoch, and record index; independent of local file offsets |
| [Quorum-durable position](wal.md#quorum-durable-position) | Last position in the contiguous history durably confirmed by the installed quorum |
| Start timestamp | Fixed snapshot version, allocated at begin or on first snapshot use depending on concurrency mode |
| Commit timestamp | One MVCC version shared by all mutations of a committed transaction |

After a primary change, [establish the selected history on a new quorum](management.md#primary-failover)
before publishing it. Storage must never apply past the group's
`quorum_durable_position`, even if later WAL bytes are locally available.

The commit timestamp must follow the snapshot and respect conflicting commit
order. A timestamp alone does not prove that data is visible. Each relevant
storage replica must [verify its safe-read timestamp](timestamps.md#safe-reads)
before serving the snapshot. The writer overlays its own staged changes
for read-your-own-writes.

Storage servers serve keys and ranges, not physical pages. They materialize
committed versions in [Fjall on local SSD](storage.md) and publish immutable
checkpoints asynchronously to shared object storage. There is no separate
page server. Neither local application nor remote checkpoint writes are on
the client commit path. Truncate WAL only when a
verified durable checkpoint and retained log can recover the required state,
including unresolved transactions and retained outcomes.

## Design influences

[Aurora DSQL](https://aws.amazon.com/blogs/database/everything-you-dont-need-to-know-about-amazon-aurora-dsql-part-3-transaction-processing/)
separates transaction processing, durable journaling, and storage. Mutgres
adopts that separation without requiring optimistic concurrency everywhere.

The trade-off is observable. If two clients read the same counter with update
intent, Service Fabric makes the second update-lock request wait. With
[DSQL's optimistic checks](https://docs.aws.amazon.com/aurora-dsql/latest/userguide/working-with-concurrency-control.html),
both clients can compute from the same old value and one transaction can fail
at commit. This matches Mutgres's optimistic mode.

[Oracle RAC](https://docs.oracle.com/en/database/oracle/oracle-database/26/racad/introduction-to-oracle-rac/overview-of-oracle-rac-architecture-and-processing.html)
coordinates access to shared database files and transfers blocks between
instance caches. Mutgres shares immutable checkpoints instead of letting
writers modify shared pages. Block ownership would not by itself
provide the dictionary's key locks.

[Spanner](https://docs.cloud.google.com/spanner/docs/whitepapers/life-of-reads-and-writes)
illustrates the distinction between a single replication group commit and
two-phase commit across groups. Mutgres uses that distinction with a
dedicated WAL service rather than putting durable state on writers.

## Failure and recovery requirements

- **Zone failure:** The three-zone example must survive one zone loss.
  In general, place at most `N - Q` members per zone to retain a quorum
  after any one zone fails. No partition without a quorum can commit.
  Shared remote storage must also tolerate the targeted failures. A single
  replica cannot guarantee recovery after loss of its disk; a checkpoint
  alone cannot recover newer writes.
- **Atomic visibility:** A snapshot across dictionaries must see all or none
  of a committed transaction. Independent local log positions are not a
  database-wide snapshot. A replica cannot advance its safe timestamp past
  an unresolved transaction that could still commit at or below that version.
- **Writer failure:** A replacement writer uses the [recovery token](connections.md#recovery-token)
  to query the decision owner, not resume a lost session. A prepared participant
  cannot infer abort from a timeout. If the owner is unreachable, report an
  [unknown outcome](connections.md#cancellation-and-commit-recovery).
- **Primary failure:** Follow the [externally managed failover protocol](management.md#primary-failover).
  Do not promote a standby based on a timeout alone. Transactions that lose
  required locks before prepare must not commit.
- **Metadata:** All writers must agree on dictionary identity, codec version,
  and current ownership. Reject stale routing, schema information, and
  checkpoint publications from former owners. Ordered scans must retain
  their snapshot across ownership changes.

## Open decisions

- How are distribution keys encoded and verified, and how are shard mappings
  changed without admitting two concurrent owners?
- How are heartbeat expiry and coordinator fencing enforced across primary
  changes, including delayed registration or prepare requests?
- How are read barriers persisted and recovered across primary changes so
  that an outstanding commit cannot appear below a published bound?
- How are checkpoint manifests published and safe WAL truncation points computed?

## Validation

Exercise both concurrency modes with the same workloads: independent keys,
a contended counter, and a transfer spanning dictionaries. Measure committed
throughput, p99 commit latency, lock waits, retries, and cross-zone traffic.

During a transfer in the three-zone deployment, interrupt the coordinator before
and after the durable decision and isolate one zone. Verify that no snapshot shows half a transfer,
no acknowledged write disappears, and reconnecting clients never need to
guess whether to repeat a commit.
