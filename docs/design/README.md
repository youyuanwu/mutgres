# Mutgres design

Mutgres is a transactional key-value database. Its dictionary API and default
locking behavior follow Service Fabric Reliable Collections. PostgreSQL
inspires how clients manage connections and transactions. Mutgres does not
implement SQL, the PostgreSQL wire protocol, or the Service Fabric runtime.

These documents describe the target design. See [prototype status](#prototype-status)
for what works today.

Start with the [Rust workspace architecture](crates.md) for crate ownership
and dependencies, or the [implementation roadmap](roadmap.md) for milestones
and their acceptance checks.

| Design document | What it covers |
| --- | --- |
| [Keys, values, and codecs](codecs.md) | Typed API, byte ordering, persistent encoding, and migrations |
| [Serialization and compatibility](serialization.md) | Vercode schemas, RPC migration, and rolling upgrades |
| [Operation errors and wire codes](errors.md) | Per-operation Rust enums, RPC mappings, and safe recovery actions |
| [Configuration and resource limits](configuration.md) | Policy scopes, initial limits, timeouts, admission control, and reload rules |
| [Transactions and concurrency](transactions.md) | Dictionary ownership, atomicity, pessimistic and optimistic modes, and shared MVCC storage |
| [Locking and conflict resolution](locking.md) | Key locks, wait queues, dictionary barriers, optimistic reservations, and restart behavior |
| [Transaction lifecycle and recovery](commit.md) | Decision ownership, durable registration, participant states, and abandoned transactions |
| [Logical timestamps and safe reads](timestamps.md) | Metadata-primary oracle, allocation and failover, snapshot versions, and replica progress |
| [Write-ahead log](wal.md) | Local log persistence with wal-db, replication positions, durability, and retention |
| [Local storage](storage.md) | Fjall backend, atomic application of committed changes, and crash recovery |
| [MVCC layout and dictionary generations](mvcc.md) | Physical records, snapshot lookup, ordered scans, and dictionary clears |
| [Vacuum and retention](vacuum.md) | Snapshot protection, version reclamation, and automatic maintenance |
| [Connections and recovery](connections.md) | Session states, pooling, cancellation, and uncertain commit outcomes |
| [Distributed multi-writer architecture](distribution.md) | Writer coordination, shard placement, replicated logs, commit paths, and recovery |
| [External management and failover](management.md) | Kubernetes operator, primary election, fencing, and the contract for other deployment platforms |

## Architecture

**Writers execute transactions, log servers establish durable outcomes, and
storage servers materialize the results.** Any writer can coordinate a
transaction. There is no single global transaction coordinator.

**One [replication factor](configuration.md#replication-factor) sets the
group size.** A single replica uses local durability without a standby.
For larger groups an external manager elects primaries; the first target
is a Kubernetes operator. Mutgres enforces the manager's decisions and
replicates WAL without embedding its own leader election protocol.

```mermaid
flowchart TB
    App["Application"] --> API["Typed dictionaries and transactions"]
    API --> Codecs["Key and value codecs"]
    Codecs --> Pool["Client connection pool"]
    Pool -->|TCP session| W["Writer servers"]
    W -->|Placement and timestamp RPCs| M["Metadata primary with timestamp oracle"]
    W -->|Locks, validation and commit| L["Log servers: synchronous WAL streaming"]
    Manager["External manager: Kubernetes operator"] -.->|Primary and epoch| L
    Manager -.->|Primary and epoch| M
    W -->|Key and range reads| S["Storage servers: MVCC and cache"]
    L -->|Committed changes| S
    S -->|Immutable checkpoints| O["Shared object storage"]
```

The [public Rust traits](../../crates/mutgres/src/lib.rs) describe the data
model without depending on a wire protocol. The [RPC adapter](../../crates/mutgres-rpc/)
translates between client requests and a provider implementing those traits.
The engine must not depend on tarpc, a TCP connection, or a particular RPC codec.
Use [Vercode](serialization.md) for internal records and as the default
structured value codec. Ordered keys retain their own encoding.

Related dictionaries can [share a distribution key](distribution.md#sharding-and-colocation)
so their updates commit through one replication group. Transactions spanning
groups use [two-phase commit](distribution.md#multiple-replication-groups) with
durable participant registration. Snapshot-only work needs no decision.
The first participating group owns the
[recoverable decision](commit.md#identity-and-discovery). Both paths support
pessimistic locking and optimistic validation.

## Prototype status

The [client](../../crates/mutgres-rpc/src/client.rs) and
[server](../../crates/mutgres-rpc/src/server.rs) use tarpc with Serde and
Bincode over **plaintext TCP**. Use them only on trusted networks.

| Area | Implemented | Not yet implemented |
| --- | --- | --- |
| Data | One typed dictionary per listener, direct Serde serialization | Vercode payloads, pluggable value codecs, and byte-oriented servers |
| Errors | Provider-wide associated error types and string backend errors over RPC | Per-operation Rust enums and stable numeric wire codes |
| Sessions | Connection-scoped transactions with 64-bit IDs | Globally unique 128-bit IDs, recovery tokens, outcome lookup, pooling, and authentication |
| Operations | Ordered pages, client-side factories, provider-side notifications | Client-assisted typed comparison, version-based updates, and remote notifications |
| Limits | Entry-count scan limit and per-call timeouts | Byte-bounded pages, negotiated budgets, and admission control |
| Storage | Provider traits and RPC adapter | Fjall backend, MVCC, database concurrency setting, wal-db backend, replicated log service, and distributed commit |
| Versioning | Transaction and commit sequence interfaces | Logical timestamp oracle, safe-read barriers, dictionary generations, and vacuum |
| Management | No cluster manager in the prototype | Kubernetes operator, external elections, and fencing |

## Open decisions

- [Serialization](crates.md#protocol-registries): Assign stable IDs alongside
  each format implementation and define the supported upgrade window.
- [Resource budgets](configuration.md#admission-control): Benchmark the
  proposed defaults and size per-group memory and queues for each deployment.
- [Commit recovery](commit.md#retention-and-validation): How long do outcomes
  remain queryable, and how are delayed requests rejected after cleanup?
- [Snapshot protection](vacuum.md#snapshot-protection): How are pins renewed
  and fenced, and what retention limits should apply?
- [External management](management.md#open-protocol-decisions): Specify how
  replicas prove safe promotion and change group membership.
- [Distributed coordination](distribution.md#open-decisions): Specify barrier
  recovery, shard migration, and checkpoint recovery.
