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
An optimistic update-intent response must carry it if this is the first
enlistment. Never dispatch an enlisted commit without its token.

If a dispatched operation could have enlisted a group but its response is
lost, cancelled or incomplete, mark the transaction failed even for a read.
This includes pessimistic point reads and optimistic update-intent reads.
Only rollback or session discard is allowed; absence of a token does not
prove zero participants. Cancellation known to precede dispatch leaves the
transaction usable. No extra round trip is needed on the successful path.

For [zero participants](commit.md#identity-and-discovery), finish the
session without a decision token. If the finish reply is lost, discard
the connection and return `CommitError::ReadOnlyFinishUnconfirmed`, not
an unknown durable outcome. The server releases any remaining snapshot
protection through normal session cleanup.

The writer checks the requested completion against its participant set
before [handoff](commit.md#commit-handoff). Reject a tokenless finish with
participants or an enlisted commit with a missing or mismatched token.
Never convert one completion into the other.

After reconnecting, the client calls `transaction_status(token)` through
any writer. It routes the lookup to the owner's current primary. The target
API distinguishes `Active`, `Preparing`, `Committed(commit_ts)`, `Aborted`,
and `Unknown`. `Unknown` describes what the caller can prove, not a durable
transaction state. A missing or expired record is not proof of abort.

## Recoverable clear

`clear` runs outside a transaction. Use the following dictionary operations
when recovery must survive dropping a future or restarting the client:

1. `prepare_clear(options)` obtains an opaque `ClearToken` from the provider.
   The writer resolves placement and selects the [decision owner](mvcc.md#clearing-a-dictionary).
   The token binds a fresh request ID, owner group, database and logical
   dictionary. Issuing it neither switches generations nor prepares a
   transaction. Losing this reply cannot cause a clear.
2. Retain the token **before** calling `clear_with_token(&token, options)`.
   Its versioned byte representation can be persisted by the caller. The
   operation borrows the token so that dropping its future cannot lose it.
3. `clear_status(&token, options)` queries the original owner through any
   writer. `Pending` means wait; `Committed` or `Aborted` is final. `Unknown`
   is not proof of abort. A repeat with the same valid token must pass the
   owner's deduplication check; an expired token or uncertain history must
   never start a fresh switch.

`clear(options)` remains a convenience operation that obtains and uses a
fresh token. It returns the token on an uncertain outcome, but a dropped
future cannot deliver an error. Do not retry with another `clear` call.

## Cancellation and commit recovery

On disconnect, abort work that has not entered [commit processing](commit.md#commit-handoff). Once a
commit request may have reached the writer, dropping the handle or cancelling
the future must not trigger a competing abort. Discard an uncertain connection
and recover the outcome independently of the session.

| Event | Client behavior |
| --- | --- |
| Interrupted write or potentially enlisting read | Fail the transaction. Cancellation is a request, not proof of rollback. |
| [Write conflict](transactions.md#optimistic-validation) | The transaction aborted. The caller can retry the whole transaction with a fresh snapshot. |
| Lost enlisted commit response | Return `CommitError::OutcomeUnknown { token }`. Query status rather than repeating the mutations. |
| Lost response to an independent `clear` | Return `ClearError::OutcomeUnknown { token }`. [Resolve the original request](#recoverable-clear) instead of clearing again. |

Status lookup does not resume a lost session. For `Active` or `Preparing`,
wait for [resolution](commit.md#recovery-protocol). For `Committed`, use the
original commit timestamp. Only retry the whole transaction after a confirmed
abort; automatic retries require explicit opt-in and replay-safe operations.
