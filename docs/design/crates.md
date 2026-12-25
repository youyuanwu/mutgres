# Rust workspace architecture

[Design overview](README.md) | [Implementation roadmap](roadmap.md)

**Keep the typed API independent of both the network and the storage engine.**
Use the same dictionary implementation over a byte-oriented provider for local
and remote access. Only [mutgres](../../crates/mutgres/) and
[mutgres-rpc](../../crates/mutgres-rpc/) exist today. The other entries below
are target boundaries, not a request to create empty crates.

## Dependency direction

An arrow means "depends on", not the direction of a runtime request.
The graph shows the main dependencies; any crate can directly import the
shared primitives in `mutgres-core`. No library depends on `mutgres-server`.

```mermaid
flowchart TB
    Server["mutgres-server"] --> API["mutgres"]
    Server --> RPC["mutgres-rpc"]
    Server --> Txn["mutgres-txn"]
    Server --> Storage["mutgres-storage"]
    Server --> Meta["mutgres-metadata"]
    Server --> Replication["mutgres-replication"]
    Server --> WAL["mutgres-wal"]
    RPC --> API
    RPC --> Codec["mutgres-codec"]
    Txn --> API
    Txn --> CC["mutgres-concurrency"]
    API --> Codec
    Replication --> WAL
    WAL --> Codec
    Storage --> Codec
    Meta --> Codec
    Codec --> Core["mutgres-core"]
    CC --> Core
```

| Crate | Responsibility | Keep out |
| --- | --- | --- |
| `mutgres-core` | Distinct types for transaction, dictionary, shard and group IDs, timestamps, epochs, logical log positions, and shared byte mutations | RPC types, serialization derives tied to a protocol, engine handles, universal errors |
| `mutgres-codec` | Ordered keys, framing, pluggable value codecs, and bounded Vercode encoding and decoding | RPC operation IDs, WAL record IDs, transaction policy |
| `mutgres` | Public traits, typed dictionary and state manager, operation errors, options, and the provider interface | tarpc, Fjall, wal-db, deployment configuration |
| `mutgres-rpc` | Remote provider, server adapter, session pool, tarpc transport, RPC messages and wire error mappings | Concrete transaction and storage engines |
| `mutgres-concurrency` | Key locks, wait queues, generation barriers, optimistic validation and reservations | Networking, WAL, storage, Kubernetes |
| `mutgres-txn` | In-process provider, transaction lifecycle, participant tracking, decision and recovery rules | Concrete RPC, log, and storage backends |
| `mutgres-wal` | Logical record schemas, durable append and replay, local wal-db adapter | Quorum policy, primary selection, MVCC reads |
| `mutgres-storage` | MVCC version selection, atomic apply, snapshots, vacuum, checkpoints, and a private Fjall adapter | Client protocol, transaction decisions, leader election |
| `mutgres-metadata` | Catalog, routing, database policy, timestamp oracle, and snapshot protection | Deployment orchestration and per-transaction decisions |
| `mutgres-replication` | Primary/standby WAL streaming, epoch enforcement, durable acknowledgments, and catch-up | External elections and application data types |
| `mutgres-server` | Library for assembling local roles and adapters, plus the configurable server binary | A second implementation of transaction, storage, or replication rules |

## Local and remote access

The typed layer owns key and value encoding, user factories, and
[typed comparisons](codecs.md#conditional-updates). Its provider accepts bytes
and explicit transaction context. It never accepts application closures or
arbitrary Rust types to run on another machine.

```text
Embedded: application -> typed dictionary -> local provider
Remote:   application -> typed dictionary -> RPC client
                                              |
                                         RPC server -> local provider
```

The `mutgres` crate defines the provider contract. `mutgres-txn` and
`mutgres-rpc` implement it for their own local and remote handles respectively.
The TCP server accepts a provider rather than constructing a storage engine.
An embedded caller uses the server library's local assembly without opening
a socket. Keep the network adapter optional for that build. A remote client
needs neither storage library. This preserves today's dependency from
`mutgres-rpc` to `mutgres`; do not re-export the RPC client from `mutgres`.

Both paths hold one exclusive transaction borrow per operation. In Phase 1,
move `Subscription`, `subscribe`, `set_rebuild_handler` and
`clear_rebuild_handler` out of `ReliableDictionary<K, V>` into a
`DictionaryNotifications<K, V>: ReliableDictionary<K, V>` extension trait.
Require it only for consumers registering handlers. Both providers support
the base dictionary contract; only notification-capable providers implement
the extension. Do not provide remote stubs until a delivery protocol exists.

## Internal interfaces

Define an interface where it is consumed. In particular, `mutgres-txn`
specifies what it needs from timestamp allocation, participant coordination,
and versioned reads. The server library adapts the metadata, log, and storage
roles to those interfaces. A single-node deployment can use direct calls;
a distributed deployment can route the same requests to other nodes.

Pass logical mutations, decisions, and replay positions across these boundaries,
not wal-db offsets or Fjall handles. Storage consumes committed changes; it
does not call back into the transaction coordinator to determine visibility.
The log role supplies authoritative versions to the concurrency controller
even when storage is behind.

### Errors and execution

- Each fallible operation owns its [Rust error enum](errors.md#rust-api-contracts).
  The public enums live in `mutgres`; internal enums live beside the operation
  that returns them. Only `mutgres-rpc` translates to numeric wire error codes.
- Use asynchronous `Send` futures for RPCs, lock waits, durability barriers,
  and other potentially blocking operations. Confirmed abort must be awaitable
  remotely. Dropping a handle can request cleanup but cannot confirm rollback
  or cancel a possibly accepted commit.
- Keep encoding, comparisons, and short in-memory state transitions synchronous.
  Run blocking storage and log work on bounded workers. Never hold an internal
  latch while awaiting I/O. Bound scan pages and queued bytes using the
  [resource budgets](configuration.md#admission-control).

### Protocol registries

The crate that interprets a format owns its stable identifiers: RPC operations
and wire errors in `mutgres-rpc`, record kinds in `mutgres-wal`, built-in codec
IDs in `mutgres-codec`, catalog formats in `mutgres-metadata`, and checkpoint
formats in `mutgres-storage`. Keep each registry in code alongside its decoder.
Reserve retired IDs and test uniqueness, unknown IDs, and golden bytes in the
same change that introduces a format. Follow the
[compatibility rules](serialization.md#compatibility-rules) rather than using
Rust enum positions or maintaining a second authoritative list in Markdown.
