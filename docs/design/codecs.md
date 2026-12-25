# Keys, values, and codecs

[Design overview](README.md) | [Transactions and concurrency](transactions.md)

Keep `K` and `V` in the user API. The client encodes them before sending a
request and decodes returned bytes. The server and storage engine operate on
byte sequences, so one engine can serve dictionaries with different Rust
types. RPC framing wraps those bytes; changing the transport must not change
the persistent encoding.

## Key ordering

Each dictionary uses a deterministic, reversible key codec. Lexicographic
comparison of encoded bytes must match Rust's `Ord`, including equality:

```text
encode(a).cmp(encode(b)) == a.cmp(b)
```

The engine can then search an index, compare range bounds, and resume a scan
without decoding keys. Use the same encoding for lookups, locks, and stored
keys so equal keys always identify the same entry.

| Key type | Encoding |
| --- | --- |
| `u32`, `u64` | Fixed-width big-endian bytes |
| `i32`, `i64` | Flip the sign bit, then write fixed-width big-endian bytes |
| `String` | UTF-8 bytes in Rust string order |
| `Vec<u8>` | Raw bytes |
| Tuples | Encode fields in order, with order-preserving boundaries for variable-length fields |

For example, `255u32` encodes as `00 00 00 FF` and `256u32` as `00 00 01 00`.
Little-endian bytes would sort these keys in the wrong order. Custom codecs
must satisfy the same ordering and round-trip requirements.

## Physical key framing

The [MVCC key](mvcc.md#physical-records) appends a timestamp to the encoded
user key. For variable-width keys, replace every `00` byte with `00 FF`,
leave other bytes unchanged, then append `00 00`. This preserves byte order
and prevents a shorter key's timestamp from sorting among its extensions.

| Encoded user key (hex) | Framed bytes (hex) |
| --- | --- |
| Empty | `00 00` |
| `61` | `61 00 00` |
| `61 00` | `61 00 FF 00 00` |
| `61 62` | `61 62 00 00` |

Only omit framing when the dictionary codec specifies a fixed width. Validate
the complete physical key before accepting a mutation, including escaping,
terminator, IDs, and timestamp. The initial [Fjall LSM implementation](https://docs.rs/lsm-tree/3.1.10/src/lsm_tree/key.rs.html#39-45)
requires this length to fit in `u16` (65,535 bytes). Reject oversized keys
before they can enter the replicated WAL.

## Storage and migration

Key size affects index fanout and cache usage. Encode into reusable buffers
and compare borrowed byte slices where possible.

Record the key codec and version in dictionary metadata. An incompatible
encoding change requires migrating existing keys and rebuilding affected
indexes, not just switching the decoder. [All writers](distribution.md#failure-and-recovery-requirements)
must agree on the codec version.

## Values

The client uses a pluggable value codec. Default to [Vercode](serialization.md)
for supported structured Rust types. Allow raw bytes and application-defined
codecs. The engine stores and replicates the encoded bytes without constructing
the application's Rust types. Values must round-trip but need not sort.

Record the value codec ID and current write version in dictionary metadata.
Each [live value](mvcc.md#physical-records) carries a format version that
resolves to an immutable codec and schema mapping for that dictionary. Retain
old mappings while any readable version depends on them. This allows gradual
value migration without changing key order. An unsupported version or decode
failure is an error, never a missing key.

## Conditional updates

`try_update` compares decoded values using Rust `PartialEq`, not serialized
bytes. For example, `0.0` and `-0.0` compare equal but have different bit
patterns. A raw byte dictionary naturally compares bytes.

- **Pessimistic:** The writer obtains the [exclusive key lock](locking.md#pessimistic-locking)
  before returning the current transaction-visible value for client comparison.
  Keep the lock through the conditional write and transaction completion.
- **Optimistic:** Compare against the transaction's snapshot plus staged
  changes. Validate the observed version and generation at commit. A successful
  comparison can still be followed by a write conflict.

Both paths return `false` for absence or mismatch and stage no replacement.
For callers that already know the committed version, offer a separate
`try_update_version` operation. The server compares the expected MVCC version
against the authoritative version of the key in the expected generation,
without decoding the value. A delete and reinsert with identical bytes must
fail an old version check. Neither operation bypasses concurrency control.
