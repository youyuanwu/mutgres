# Serialization and compatibility

[Design overview](README.md) | [Key and value codecs](codecs.md) | [Write-ahead log](wal.md)

**Use [Microsoft Vercode](https://github.com/microsoft/vercode) for internal
records and as the default codec for supported Rust value types.** Its Rust
derives support versioned field additions and native 128-bit transaction IDs
without a separate schema compiler. The trade-off is that field order matters.
The design targets [Vercode 0.7](https://docs.rs/vercode/0.7.0/vercode/);
the library version is not the version of a Mutgres record.

## Format boundaries

| Data | Encoding |
| --- | --- |
| User keys and MVCC index keys | [Order-preserving binary encoding](codecs.md#key-ordering), not Vercode's little-endian integers |
| User values | [Client-selected codec](codecs.md#values); servers carry opaque bytes |
| Client and internal RPC payloads | Versioned Vercode messages with stable numeric operation IDs and [wire error codes](errors.md#rpc-mapping) |
| Logical WAL and transaction records | [Vercode record envelope](wal.md#record-encoding) and type-specific payloads |
| Catalog, replicated metadata, checkpoint manifests | Independently versioned Vercode schemas |
| Checkpoint data files | Separate storage format, still open |

Keep RPC and persistent schemas separate even when both use Vercode.
Changing a request or transport must not change how a replica replays old
WAL or restores a checkpoint. A future cross-language adapter can translate
the protocol without rewriting user data.

## RPC migration

The [prototype](README.md#prototype-status) serializes typed requests directly
with Serde and Bincode. First, keep tarpc's existing transport and carry
Vercode-encoded application messages in byte payloads. This still uses
Bincode for the outer tarpc envelope. Do not assume old typed clients can
decode the new messages; distinguish protocol versions before dispatch.

Later, replace the outer Bincode encoding with a custom
[tarpc transport](https://docs.rs/tarpc/0.38.0/tarpc/trait.Transport.html)
that also handles request IDs, deadlines, responses, errors, and cancellation.
Neither step requires gRPC or a change to stored records.

## Compatibility rules

1. **Freeze published layouts.** Vercode orders fields by version, then
   declaration order. Never reorder fields within a version, change their
   types, or add fields to an already published version. Use fixed-width
   integer types, not `usize` or `isize`.
2. **Add fields at a higher `#[version(n)]` only when the default is safe.**
   New readers default missing fields; old readers skip unknown trailing
   fields. A new mandatory behavior requires a negotiated capability or
   incompatible format version. Never default a missing safety requirement.
3. **Assign stable numeric IDs.** Do not derive operation or record identity
   from Rust enum order. Inserting a variant can reinterpret existing bytes.
   Never reuse retired IDs or map an unknown code to a valid default action.
4. **Validate the entire frame.** Bound lengths and collection sizes, check
   required fields and supported versions, and reject trailing bytes outside
   the frame. Top-level `deserialize` alone permits trailing input. For a
   single record, compare the byte count returned by
   [`VerCodable::read_version`](https://docs.rs/vercode/0.7.0/vercode/trait.VerCodable.html)
   with the supplied length.
5. **Preserve original bytes.** Skipping fields is not preserving them. An old
   reader that decodes and re-encodes a newer record can discard data. Forward
   the original encoding during replication. Refuse lossy read-modify-write
   operations on newer schemas.

## Rolling upgrades

Deploy compatible readers first. Enable new writes only when every node that
may consume, replay, or take over that format supports it. Gate rollback if
the previous binary cannot safely interpret the new state. Keep old decoders
until retained WAL, checkpoints, and live data no longer require them.

Keep golden byte fixtures for each supported version. Test old and new readers
in both directions, byte-preserving forwarding, unknown operation IDs, missing
mandatory fields, truncated frames, and replay after restart. Include the case
where a new reader can read an old record but an old writer would lose a new
field on rewrite.
