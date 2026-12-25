# Connections and recovery

[Design overview](README.md) | [Distributed multi-writer architecture](distribution.md)

Adopt [PostgreSQL's session model](https://www.postgresql.org/docs/current/protocol-flow.html),
not its message encoding. One TCP connection represents one session with at
most one active transaction. Concurrent transactions use separate pooled
connections. This makes transaction ownership implicit on the wire and gives
the server a clear cleanup boundary.

## Session lifecycle

At startup, negotiate the [protocol version and capabilities](serialization.md#rpc-migration)
and [resource limits](configuration.md#configuration-scopes), authenticate
the client, then report readiness. Responses carry
[structured wire errors](errors.md#rpc-mapping) when applicable and the
session's transaction status, analogous to `ReadyForQuery`:

| Status | Allowed behavior |
| --- | --- |
| Idle | Begin a transaction or perform an independent operation |
| In transaction | Run dictionary operations, commit, or roll back |
| Failed transaction | Roll back before accepting more dictionary operations |

`begin_transaction` checks out a connection to any healthy writer. That writer
coordinates the transaction, even when it touches several shards. The transaction
owns the connection until the writer confirms it is idle. On drop before
commit, roll back before reuse or discard the connection. If pipelining is
added, execute requests in order and stop dependent operations after an error
until a synchronization boundary.

## Recovery token

The client receives a globally unique 128-bit transaction ID at begin.
Once the first group joins, the writer returns an opaque recovery token
containing the ID and the [decision group ID](commit.md#identity-and-discovery).
Retain it outside the transaction handle before sending commit, including
on the single-group path. The token names a group, not a server address.

After reconnecting, the client calls `transaction_status(token)` through
any writer. It routes the lookup to the owner's current primary. The target
API distinguishes `Active`, `Preparing`, `Committed(commit_ts)`, `Aborted`,
and `Unknown`. `Unknown` describes what the caller can prove, not a durable
transaction state. A missing or expired record is not proof of abort.

## Cancellation and commit recovery

On disconnect, abort work that has not entered commit processing. Once a
commit request may have reached the writer, dropping the handle or cancelling
the future must not trigger a competing abort. Discard an uncertain connection
and recover the outcome independently of the session.

| Event | Client behavior |
| --- | --- |
| Interrupted write | Do not commit uncertain work. Cancellation is a request, not proof of rollback. |
| [Write conflict](transactions.md#optimistic-validation) | The transaction aborted. The caller can retry the whole transaction with a fresh snapshot. |
| Lost commit response | Return `CommitError::OutcomeUnknown { token }`. Query status rather than repeating the mutations. |
| Lost response to an independent `clear` | Return `ClearError::OutcomeUnknown { request_id }`. [Resolve the original request](errors.md#recovery-depends-on-execution) instead of clearing again. |

Status lookup does not resume a lost session. For `Active` or `Preparing`,
wait for [resolution](commit.md#recovery-protocol). For `Committed`, use the
original commit timestamp. Only retry the whole transaction after a confirmed
abort; automatic retries require explicit opt-in and replay-safe operations.
