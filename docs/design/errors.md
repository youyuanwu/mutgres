# Operation errors and wire codes

[Design overview](README.md) | [Serialization](serialization.md) | [Connections and recovery](connections.md)

**Each fallible API returns its own Rust error enum, including internal APIs.**
Only the RPC adapter translates errors to and from stable numeric codes. An
application should be able to match the failures of `add` without handling
commit, replication, or storage-engine errors that `add` cannot return.

## Rust API contracts

Use `Result<T, OperationError>` with a concrete enum named for the operation.
Do not use a crate-wide `Error`, one associated `Self::Error` for an entire
trait, or a Rust wrapper around a numeric code. Keep infallible methods
infallible. Examples of target signatures:

| API | Result | Example error variants |
| --- | --- | --- |
| `add` | `Result<(), AddError>` | `KeyAlreadyExists`, `LockTimeout`, `ValueEncoding` |
| `try_add` | `Result<bool, TryAddError>` | `LockTimeout`, `ValueEncoding` |
| `try_get_value` | `Result<Option<V>, TryGetValueError>` | `LockTimeout`, `ValueDecoding`, `SnapshotTooOld` |
| `try_update` | `Result<bool, TryUpdateError>` | `LockUpgradeConflict`, `ValueDecoding`, `ValueEncoding` |
| `commit` | `Result<Commit, CommitError>` | `WriteConflict`, `LockLost`, `ReadOnlyFinishUnconfirmed`, `OutcomeUnknown { token }` |
| `abort` | `Result<(), AbortError>` | `AlreadyCommitted`, `ConfirmationLost` |
| `prepare_clear` | `Result<ClearToken, PrepareClearError>` | `DictionaryNotFound`, `OwnerUnavailable` |
| `clear_with_token` | `Result<(), ClearWithTokenError>` | `InvalidToken`, `TokenExpired`, `LockTimeout`, `OutcomeUnknown` |
| `clear_status` | `Result<ClearStatus, ClearStatusError>` | `InvalidToken`, `OwnerUnavailable` |
| `clear` | `Result<(), ClearError>` | `LockTimeout`, `OutcomeUnknown { token }` |
| `transaction_status` | `Result<TransactionStatus, TransactionStatusError>` | `InvalidToken`, `OwnerUnavailable` |

These examples are not exhaustive. Use the same operation-specific types
for local and remote implementations of a public API. Distinguish opening a
scan (`CreateEnumerableError`) from failure while reading an entry
(`ReadEntryError`). Preserve normal conditional results: an existing key
means `Err(AddError::KeyAlreadyExists)` for `add` but `Ok(false)` for
`try_add`. Absence on lookup is `Ok(None)`, not a decoding or transport error.

Internal interfaces follow the same rule. For example, lock acquisition
returns `AcquireLockError`, WAL append returns `AppendError`, and WAL flush
returns `FlushError`. Carry relevant context in variants, implement
`std::error::Error`, and preserve local causes through `source()` where useful.
Share payload types such as a lock wait duration or a recovery token, not a
catch-all error enum. Convert explicitly where the caller has enough context
to decide what a lower-level failure means.

## RPC mapping

```text
AcquireLockError::Timeout
    -> AddError::LockTimeout
    -> WireError { code: 4002, ... }
    -> AddError::LockTimeout
```

The server maps a typed failure to a [Vercode](serialization.md) wire error.
The client decodes it using the **operation and code together**. For example:

| Wire code | Operation | Client result |
| --- | --- | --- |
| `2003` Key already exists | `add` | `Err(AddError::KeyAlreadyExists)` |
| `4002` Lock timeout | `add` | `Err(AddError::LockTimeout)` |
| `4002` Lock timeout | `try_get_value` | `Err(TryGetValueError::LockTimeout)` |
| `4001` Write conflict, confirmed abort | `commit` | `Err(CommitError::WriteConflict)` |
| `3004` Commit outcome unknown | `commit` | `Err(CommitError::OutcomeUnknown { token })` |

Keep the numeric registry in the protocol layer. Assign explicit `u32` codes,
never derive them from enum positions, and never reuse retired codes. Local
failures that cannot cross RPC need no wire code. A transport failure with
no response is classified locally, not fabricated as a server error.

The wire envelope carries the code, transaction disposition, and optional
structured details such as retry delay, group ID, epoch, or recovery token.
Diagnostic text is optional and never parsed for control flow. Do not send
internal error chains, credentials, or raw keys and values.

Preserve unrecognized codes for diagnostics. Unknown codes, codes invalid
for the operation, and malformed details must not become successful results
or authorize a retry. Report an operation-specific protocol failure unless
the outcome may already be durable, in which case preserve that uncertainty.

## Resource limits

Map [resource limits](configuration.md#accounting-and-enforcement) to variants
of the affected operation's error enum. Distinguish `KeyTooLarge`,
`ValueTooLarge`, `TransactionTooLarge`, `LockLimitExceeded`, and
`ParticipantLimitExceeded` from temporary `ServerBusy` or `ResourceExhausted`
conditions. Report active lifetime and idle expiry as `TransactionExpired`
and `IdleTransactionExpired`, respectively. Do not retry an unchanged request
that exceeds a hard limit. Temporary pressure permits backoff only when the
execution outcome makes retry safe.

## Recovery depends on execution

The error cause alone cannot determine whether a retry is safe. For example,
a deadline can expire before dispatch, during a staged write, or after the
commit decision. Keep the session state and transaction disposition separate
from the error code. Do not expose a universal `is_retryable` flag.

| What is known | Required behavior |
| --- | --- |
| Rejected or cancelled before dispatch | Leave the active transaction usable. |
| Stale route or busy server, proven not executed | Refresh routing or back off within the original deadline, only if transaction authority is still valid. |
| Interrupted staged write or potentially enlisting read | Prevent commit and coordinate rollback. Do not infer that no group joined from a missing reply. |
| Active transaction lost a grant or timed out waiting for a lock | Follow [lock cleanup](locking.md#queues-upgrades-and-timeouts). A prepared participant must consult the decision owner. |
| Confirmed abort due to a transient conflict | Allow an explicit, replay-safe retry of the entire transaction with a fresh snapshot. |
| Enlisted commit possibly accepted, no definitive response | Return `CommitError::OutcomeUnknown` with the retained token. [Resolve the outcome](connections.md#recovery-token) before retrying. |
| Zero-participant finish reply lost | Return `CommitError::ReadOnlyFinishUnconfirmed`; there is no durable outcome to query. |
| Independent mutation possibly accepted | Resolve using the [retained clear token](connections.md#recoverable-clear) or equivalent stable request identity. Never blindly replay the mutation. |

Independently committed operations such as [clear](mvcc.md#clearing-a-dictionary) need durable request
deduplication and outcome lookup. Reusing an ID for the same request returns
the original outcome; reject a different payload under that ID. A second clear
under a fresh ID could delete entries inserted after the first one succeeded.

Test each mapping in both directions, including the same code on different
operations, distinct causes with identical messages, unknown codes, pre-dispatch
cancellation, and lost responses after successful commit or clear.
