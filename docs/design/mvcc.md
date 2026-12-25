# MVCC layout and dictionary generations

[Design overview](README.md) | [Local storage](storage.md) | [Vacuum and retention](vacuum.md)

**Mutgres stores committed versions as distinct, ordered keys in Fjall.**
Both [concurrency modes](transactions.md#database-wide-concurrency-control)
use the same representation. The writer overlays its own staged changes.
Prepared mutations remain invisible until the [decision owner](commit.md)
confirms commit.

## Physical records

A logical dictionary ID is stable across clears. Each generation has a fresh
64-bit **physical dictionary ID**. The versioned catalog maps the logical ID
and generation start timestamp to that physical ID. Data records need only
the physical ID, not a separate logical ID and generation number.

```text
data key, in byte comparison order:
| shard ID | physical dictionary ID | framed user key | !commit_ts |
| 8 bytes  | 8 bytes                | variable        | 8 bytes    |

data value:
| 0x00 |                                 deletion tombstone
| 0x01 | value format version | payload  live value, possibly empty payload
```

The [value format version](codecs.md#values) selects the decoder, not the
MVCC revision. A tombstone has no payload or value format version.

Encode all fixed-width key fields as unsigned big-endian integers. Complement
the 64-bit commit timestamp before encoding it. This puts the newest version
first within each logical key, as in [TiKV's MVCC layout](https://tikv.org/docs/6.5/reference/architecture/storage/#mvcc).
Use the [key framing rules](codecs.md#physical-key-framing) to keep a key and
its extensions in separate ranges. The fixed key overhead is 24 bytes before
framing. Neither a local Fjall sequence number nor a WAL offset determines
version order.

## Point reads and scans

1. Determine the required read version `R`. Snapshot operations use the
   transaction's fixed snapshot. Pessimistic point reads use the current
   committed version protected by the key lock.
2. Check [retention and replica readiness](vacuum.md#snapshot-protection)
   for both catalog and data. Resolve the newest generation starting at or
   before `R`, not necessarily the latest generation in the catalog.
3. Form the exact prefix `P = shard ID | physical dictionary ID | framed key`.
   Seek to `P | big_endian(!R)` and take the first record still under `P`.
   No match or a tombstone means absent. Never fall through a visible
   tombstone to an older value.

For example, the following history is stored newest first:

| Commit timestamp | Record | Reads that select it |
| --- | --- | --- |
| 150 | Put `Carol` | `R >= 150` |
| 130 | Delete | `130 <= R < 150` returns absent |
| 110 | Put `Bob` | `110 <= R < 130` |
| 100 | Put `Alice` | `100 <= R < 110` |

Below 100 the key is absent, provided the snapshot is still retained.

For enumeration, select at most one visible version per key. Merge the
writer's staged inserts, updates, and deletes with those results and merge
[shard streams](distribution.md#sharding-and-colocation) in logical key order.
Bound each [scan page](configuration.md#scan-pagination) by entries and bytes.
Resume a page after the last **logical key**, not its particular version.
Keep the same snapshot and generation across pages. Count visible keys, not
physical versions.

## Clearing a dictionary

`clear` commits independently of the caller's transaction. It switches the
catalog mapping instead of writing a tombstone per key or calling Fjall's
whole-keyspace `clear`, which would affect other dictionaries too.

```mermaid
flowchart LR
    D["Users: logical ID 10"] --> C["Versioned catalog"]
    C -->|Read at 150| A["Physical ID 1001: Alice, Bob"]
    C -->|Clear commits at 200| B["Physical ID 1002: initially empty"]
    B -->|Insert at 220| N["Physical ID 1002: David"]
    A -.->|After protection ends| V["Background vacuum"]
```

1. Serialize generation changes for the dictionary and allocate a new,
   never-reused physical ID. Include the expected old ID in the operation.
2. Acquire exclusive [dictionary barriers](locking.md#dictionary-barriers)
   across affected groups. Respect existing pessimistic locks and resolve
   conflicting prepared work.
   Optimistic writers must validate their generation before committing. A
   stale write must fail, never silently move to the new generation.
3. Use one [atomic decision](distribution.md#commit-paths) and one clear
   timestamp across shards. Record the mapping in replicated history so
   replay installs the same physical ID. An aborted clear changes nothing.
4. Snapshots before the clear keep using the old generation. Snapshots at or
   after it use the new one. Retain the old mapping and data until
   [vacuum can reclaim them](vacuum.md#version-reclamation).

The foreground work scales with participating groups, not the number of
keys. The next scan can seek directly into the new generation. Physical
reclamation still costs I/O and happens later.
