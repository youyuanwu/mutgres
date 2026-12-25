# Configuration and resource limits

[Design overview](README.md) | [Connections](connections.md) | [Operation errors](errors.md)

**Bound both bytes and counts.** A transaction with few large values can
exhaust memory; one with many small keys can exhaust the lock table. Enforce
whichever limit is reached first. The values below are initial engineering
targets for benchmarking, not production sizing guidance or settings already
implemented by the prototype.

## Configuration scopes

| Scope | Source of truth | Examples |
| --- | --- | --- |
| Cluster | Durable cluster configuration and installed group membership | Replication factor, placement, supported protocol capabilities |
| Database | Replicated catalog | Concurrency mode, transaction limits, default deadlines, retention policy |
| Node | Deployment configuration | Server roles, memory budget, worker counts, local paths and caches |
| Operation | Client request within negotiated limits | Shorter deadline, cancellation, scan page size |

Database policy follows the database across nodes. A local setting cannot
change transaction semantics. A node short on capacity rejects new work
rather than silently changing the database limits. Clients can request
smaller results or shorter waits, never override a safety limit.

## Replication factor

`replication.factor` is the only replica-count setting. It is a positive
integer `N` (default `3`) counting **all** members of each WAL and metadata
group, including the primary. It does not count writers or storage caches.
Derive the durable quorum `Q = floor(N / 2) + 1` using integer division.
There is no separate quorum setting.

| Factor `N` | Durable quorum `Q` | Required standby flushes | Unavailable standbys tolerated |
| ---: | ---: | ---: | ---: |
| 1 | 1 | 0 | 0 |
| 2 | 2 | 1 | 0 |
| 3 | 2 | 1 | 1 |
| 4 | 3 | 2 | 1 |
| 5 | 3 | 2 | 2 |

Reject zero, invalid counts and duplicate members. Install exactly `N`
distinct members at creation. Compute quorum from the installed membership,
never the number of reachable replicas. A restart, reload or outage cannot
shrink a group to one. Changing the factor requires a safe
[membership transition](management.md#open-protocol-decisions), not a
configuration edit. Until that protocol exists, keep membership fixed.

### Standalone bootstrap

When creating a database with one member, explicitly set the cluster factor:

```toml
[replication]
factor = 1
```

Without this setting creation requires three members. Reject a one-member
bootstrap with the default rather than inferring the factor from the node's
roles. Reopening uses the installed membership.

## Database defaults

The following TOML illustrates the values stored in the catalog, not
independent overrides in each server's configuration file.

```toml
[database]
concurrency_control = "pessimistic"

[database.limits]
max_key_size = "16KiB"
max_value_size = "1MiB"
max_transaction_size = "16MiB"
max_mutations = 10000
max_locks = 10000
max_lock_key_bytes = "4MiB"
max_participants = 64
max_logical_wal_record_size = "24MiB"

[database.timeouts]
operation = "4s"
transaction = "60s"
idle_transaction = "30s"

[database.scan]
default_entries = 256
max_entries = 4096
max_bytes = "4MiB"
```

### Accounting and enforcement

- Measure keys and values **after client encoding**, before transport
  compression. Separately check the [complete physical key](codecs.md#physical-key-framing).
  A 16 KiB all-zero variable-width key expands to 32,794 bytes including
  framing, IDs, and timestamp, within Fjall's 65,535-byte limit.
- The writer tracks affected data across all participating groups. Charge
  encoded mutations, retained lock and validation keys, and transaction
  metadata. Do not charge streamed read values to the transaction after they
  are released; charge their buffers to the node while live. Sixteen 1 MiB
  values alone fill the byte budget before accounting for keys and metadata.
- Count distinct mutated keys, distinct locked or reserved keys, and enlisted
  replication groups. Reacquiring a held lock does not consume another slot.
  Cap retained key bytes independently: 10,000 keys of 16 KiB would otherwise
  consume 156.25 MiB before lock bookkeeping.
- Check limits incrementally before staging work. Before durable registration
  or prepare, verify that each encoded participant record, including its
  [WAL envelope](wal.md#record-encoding), fits the logical record limit and
  its replication message fits the internal frame limit. Reserve space for
  the decision and recovery records. A participant also enforces its local
  bounds; it must not assume that the writer checked them.

### Deadlines

Use monotonic elapsed time, not MVCC timestamps. Queueing, lock waits, RPCs,
and retries consume the same operation budget. Pass the remaining duration
across servers, never a process-local clock reading. A lock wait gets at most
the remaining operation time. The active transaction lifetime also bounds
each operation; the idle transaction timer applies between requests.

On active transaction expiry, prevent further writes and coordinate cleanup.
Serialize expiry with the [commit handoff](commit.md#commit-handoff).
Once the group owns a pending commit or distributed prepare has started,
expiry triggers outcome recovery, not unilateral rollback. Expiration alone
cannot release a [snapshot pin](vacuum.md#snapshot-protection).

### Scan pagination

Stop a page at the first entry-count or encoded-byte limit. Account for the
complete serialized response, including continuation metadata, within the
negotiated client frame. Check the next entry before adding it to the page;
do not collect an unbounded result and truncate it after serialization.

If more entries remain, continue after the last returned logical key at the
same snapshot and generation. A short page is not necessarily the final page.
If even one entry cannot fit, return an explicit size error rather than an
empty page that cannot advance. In the prototype, eight 1 MiB values plus
framing already exceeded the default 8 MiB transport limit and closed the
connection.

## Node configuration

This node example runs all four roles. It does not set cluster membership;
for a one-member database also use the [standalone bootstrap](#standalone-bootstrap).

```toml
[node]
roles = ["writer", "log", "storage", "metadata"]
memory_budget = "2GiB"

[network]
client_max_frame = "8MiB"
internal_max_frame = "32MiB"
connect_timeout = "5s"
idle_connection_timeout = "15m"

[storage]
backend = "fjall"
path = "./data"
block_cache = "128MiB"
memtable_size = "32MiB"
worker_threads = 2

[wal]
backend = "wal-db"
path = "./wal"
segment_size = "64MiB"
max_record_size = "64MiB"

[vacuum]
enabled = true
max_workers = 2
batch_size = 1000
```

The client frame bounds one RPC, not an entire interactive transaction.
The internal frame must carry a logical WAL record plus protocol overhead.
The wal-db record ceiling also applies during recovery; it is not permission
to accept larger new writes. If retained records exceed a peer's frame size,
require compatible framing or chunked transfer before replication.

## Admission control

Size the process against its container memory limit on Kubernetes, not host
RAM. Budget all colocated roles together. The following split is illustrative;
it is not a set of independent per-role allocations.

| Consumer | Share |
| --- | ---: |
| Fjall cache and memtables across keyspaces | 30% |
| Active transaction buffers | 15% |
| Lock tables and reservations | 10% |
| RPC and replication buffers | 10% |
| WAL buffers | 5% |
| Vacuum and background work | 5% |
| Runtime, OS cache, and headroom | 25% |

```mermaid
flowchart TD
    R["Incoming work"] --> L{"Within hard limits?"}
    L -->|No| E["Return operation-specific limit error"]
    L -->|Yes| B{"Can reserve capacity?"}
    B -->|Yes| A["Reserve, execute, then release"]
    B -->|No| Q{"Queue capacity and time left?"}
    Q -->|Yes| W["Wait in bounded queue"]
    W -->|Capacity available| B
    W -->|Deadline or cancellation| D["Remove waiter and report failure"]
    Q -->|No| F["Reject new work"]
```

Bound queue entries, aggregate queued bytes, decoded allocations, and
in-flight requests. Enforce per-group and node-wide lock memory budgets.
Reserve separate capacity for commit completion, abort, replication, and
recovery. Never evict a live lock or discard a prepared reservation to
admit more work. Disk pressure must not bypass [safe WAL truncation](wal.md#recovery-and-retention).

## Applying changes

| Setting | When changes take effect |
| --- | --- |
| WAL segment size | At log creation; existing segments require migration |
| Physical key encoding or storage location | Migration or coordinated restart as appropriate |
| Replication factor or concurrency mode | Coordinated membership or database transition |
| Transaction limits and lifetime | New transactions; pin the policy for in-flight work |
| Operation defaults | New operations, without extending existing deadlines |
| Memory budgets, vacuum throttles, logging | Controlled runtime adjustment; drain excess usage before admitting more |

Require explicit units for sizes and durations. Reject unknown fields,
overflow, invalid ranges, and inconsistent limits before activation. For
example, a legal maximum entry must fit a page and a page must fit a client
response. Reject an invalid reload as a unit and retain the previous valid
configuration. Expose effective values, their sources, and pending changes.

Lowering admission limits must not make historical data unreadable, block
WAL replay, or strand prepared transactions. Verify upgrade and rollback
compatibility before reducing any decoder or recovery ceiling.
