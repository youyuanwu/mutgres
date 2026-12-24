//! Transactional key-value interfaces modeled on Service Fabric's
//! [Reliable Dictionary](https://learn.microsoft.com/en-us/dotnet/api/microsoft.servicefabric.data.collections.ireliabledictionary-2).
//!
//! The storage provider supplies the transaction. Operations on different
//! dictionaries can participate in it if they share the same transaction type.
//!
//! ```
//! use mutgres::{Commit, ReliableDictionary, Transaction};
//!
//! async fn increment<D: ReliableDictionary<String, u64>>(
//!     counters: &D,
//!     mut tx: D::Transaction,
//!     key: String,
//! ) -> Result<(u64, Commit), D::Error> {
//!     let count = counters.add_or_update(
//!         &mut tx, key, |_| 1, |_, old| old + 1, Default::default(),
//!     ).await?;
//!     Ok((count, tx.commit().await?))
//! }
//! ```

use futures_core::stream::BoxStream;
use std::error::Error;
use std::time::Duration;
pub use tokio_util::sync::CancellationToken;

/// Identifies an applied transaction and its position in the commit log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Commit {
    pub transaction_id: i64,
    pub sequence_number: i64,
}

/// An atomic unit of work. Dropping an uncommitted transaction must abort it.
/// Both explicit completion methods consume the transaction to prevent reuse.
pub trait Transaction: Send + Sized {
    type Error: Error + Send + Sync + 'static;

    fn transaction_id(&self) -> i64;

    /// The sequence number of the snapshot visible to this transaction.
    fn visibility_sequence_number(
        &mut self,
    ) -> impl Future<Output = Result<i64, Self::Error>> + Send;

    fn commit(self) -> impl Future<Output = Result<Commit, Self::Error>> + Send;

    fn abort(self) -> Result<(), Self::Error>;
}

/// Per-operation overrides. Timeouts and cancellation must surface as errors,
/// not as missing keys or failed comparisons.
#[derive(Clone, Debug, Default)]
pub struct OperationOptions {
    /// Use the provider's default timeout when absent.
    pub timeout: Option<Duration>,
    /// Cloned options share the same cancellation signal.
    pub cancellation: Option<CancellationToken>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LockMode {
    /// Let the operation and transaction isolation level determine the lock.
    #[default]
    Default,
    /// Reserve the key for a possible write in this transaction.
    Update,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EnumerationMode {
    #[default]
    Unordered,
    /// Ascending key order.
    Ordered,
}

pub trait ReliableState: Send + Sync {
    /// Unique name of this state within its provider.
    fn name(&self) -> &str;
}

pub trait ReliableCollection: ReliableState {
    type Error: Error + Send + Sync + 'static;
    type Transaction: Transaction<Error = Self::Error>;

    /// Count the entries visible to `tx`, including its own writes.
    fn get_count(
        &self,
        tx: &mut Self::Transaction,
    ) -> impl Future<Output = Result<u64, Self::Error>> + Send;

    /// Remove all entries independently of any caller transaction.
    fn clear(
        &self,
        options: OperationOptions,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;
}

/// A stream of owned entries. Reading the next entry can itself fail.
pub type Entries<'a, K, V, E> = BoxStream<'a, Result<(K, V), E>>;

/// A change being applied to the dictionary. Rebuilds use [`RebuildHandler`] instead.
#[derive(Debug)]
pub enum DictionaryChange<'a, K, V> {
    Add {
        commit: Commit,
        key: &'a K,
        value: &'a V,
    },
    Update {
        commit: Commit,
        key: &'a K,
        value: &'a V,
    },
    Remove {
        commit: Commit,
        key: &'a K,
    },
    Clear {
        sequence_number: i64,
    },
}

/// Observes committed changes synchronously. Keep this work short: applying
/// the change cannot finish until the handler returns.
pub trait ChangeHandler<K, V>: Send + Sync {
    fn on_change(&self, change: DictionaryChange<'_, K, V>);
}

/// Processes a snapshot during copy, restore or recovery. The provider must
/// await the handler before applying subsequent changes and fail the rebuild
/// if the handler returns an error.
///
/// ```
/// use futures_util::{StreamExt, stream};
/// use mutgres::{ChangeHandler, DictionaryChange, Entries, RebuildHandler, ReliableDictionary};
///
/// struct Log(String);
///
/// impl ChangeHandler<String, u64> for Log {
///     fn on_change(&self, change: DictionaryChange<'_, String, u64>) {
///         println!("{}: {change:?}", self.0);
///     }
/// }
///
/// impl<E> RebuildHandler<String, u64, E> for Log {
///     async fn on_rebuild(&self, mut entries: Entries<'_, String, u64, E>) -> Result<(), E> {
///         while let Some(entry) = entries.next().await {
///             let (key, value) = entry?;
///             println!("{}: {key} = {value}", self.0);
///         }
///         Ok(())
///     }
/// }
///
/// fn watch<D: ReliableDictionary<String, u64>>(d: &D) -> D::Subscription {
///     d.set_rebuild_handler(Log(d.name().to_owned()));
///     d.subscribe(Log(d.name().to_owned()))
/// }
///
/// #[tokio::main(flavor = "current_thread")]
/// async fn main() {
///     let log = Log("counters".into());
///     let entries = stream::iter([Ok(("hits".into(), 42)), Err("read failed")]);
///     assert_eq!(log.on_rebuild(Box::pin(entries)).await, Err("read failed"));
/// }
/// ```
pub trait RebuildHandler<K, V, E>: Send + Sync {
    fn on_rebuild(
        &self,
        entries: Entries<'_, K, V, E>,
    ) -> impl Future<Output = Result<(), E>> + Send;
}

/// A transactional dictionary. Implementations must not expose stored keys or
/// values for mutation outside dictionary operations.
///
/// Each operation borrows the transaction exclusively until it finishes.
/// Different transactions can proceed concurrently.
///
/// ```compile_fail,E0499
/// use mutgres::ReliableDictionary;
///
/// async fn overlap<D: ReliableDictionary<u32, u32>>(d: &D, tx: &mut D::Transaction) {
///     let first = d.get_count(tx);
///     let second = d.get_count(tx);
///     let _ = (first.await, second.await);
/// }
/// ```
pub trait ReliableDictionary<K: Ord, V>: ReliableCollection {
    /// Dropping the guard unregisters the associated change handler.
    type Subscription: Send;

    /// Insert a new entry, returning an error if the key already exists.
    fn add(
        &self,
        tx: &mut Self::Transaction,
        key: K,
        value: V,
        options: OperationOptions,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Insert only if absent. An existing key returns `Ok(false)`.
    fn try_add(
        &self,
        tx: &mut Self::Transaction,
        key: K,
        value: V,
        options: OperationOptions,
    ) -> impl Future<Output = Result<bool, Self::Error>> + Send;

    /// Insert or unconditionally replace the value.
    fn set(
        &self,
        tx: &mut Self::Transaction,
        key: K,
        value: V,
        options: OperationOptions,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Atomically insert or replace, calling only the applicable factory and
    /// returning the resulting value. Use `|_| value` for a precomputed insert.
    fn add_or_update(
        &self,
        tx: &mut Self::Transaction,
        key: K,
        add: impl FnOnce(&K) -> V + Send,
        update: impl FnOnce(&K, &V) -> V + Send,
        options: OperationOptions,
    ) -> impl Future<Output = Result<V, Self::Error>> + Send;

    /// Return the existing value or atomically create, insert and return it.
    fn get_or_add(
        &self,
        tx: &mut Self::Transaction,
        key: K,
        add: impl FnOnce(&K) -> V + Send,
        options: OperationOptions,
    ) -> impl Future<Output = Result<V, Self::Error>> + Send;

    fn contains_key(
        &self,
        tx: &mut Self::Transaction,
        key: &K,
        lock: LockMode,
        options: OperationOptions,
    ) -> impl Future<Output = Result<bool, Self::Error>> + Send;

    /// Return `Ok(None)` if the key is absent.
    fn try_get_value(
        &self,
        tx: &mut Self::Transaction,
        key: &K,
        lock: LockMode,
        options: OperationOptions,
    ) -> impl Future<Output = Result<Option<V>, Self::Error>> + Send;

    /// Replace the value only if it equals `comparison_value`. Absence and
    /// mismatches both return `Ok(false)` without changing the dictionary.
    fn try_update(
        &self,
        tx: &mut Self::Transaction,
        key: &K,
        new_value: V,
        comparison_value: &V,
        options: OperationOptions,
    ) -> impl Future<Output = Result<bool, Self::Error>> + Send
    where
        V: PartialEq;

    /// Remove and return the previous value, or `Ok(None)` if absent.
    fn try_remove(
        &self,
        tx: &mut Self::Transaction,
        key: &K,
        options: OperationOptions,
    ) -> impl Future<Output = Result<Option<V>, Self::Error>> + Send;

    /// Stream a transaction snapshot, optionally restricted by a key predicate.
    /// Drop the stream before using the transaction again.
    fn create_enumerable<'a>(
        &'a self,
        tx: &'a mut Self::Transaction,
        filter: Option<&'a (dyn Fn(&K) -> bool + Sync)>,
        mode: EnumerationMode,
    ) -> impl Future<Output = Result<Entries<'a, K, V, Self::Error>, Self::Error>> + Send;

    /// Invoke `handler` synchronously as each committed change is applied.
    #[must_use = "dropping the subscription unregisters the handler"]
    fn subscribe(&self, handler: impl ChangeHandler<K, V> + 'static) -> Self::Subscription;

    /// Register a handler, replacing any previous one.
    fn set_rebuild_handler(&self, handler: impl RebuildHandler<K, V, Self::Error> + 'static);

    /// Unregister the current rebuild handler.
    fn clear_rebuild_handler(&self);
}
