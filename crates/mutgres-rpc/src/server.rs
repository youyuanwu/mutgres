use crate::{Operation, Reply, Request, Response};
use futures_util::{StreamExt, TryStreamExt};
use mutgres::{
    CancellationToken, EnumerationMode, LockMode, OperationOptions, ReliableDictionary, Transaction,
};
use serde::{Serialize, de::DeserializeOwned};
use std::{collections::HashMap, io, sync::Arc, time::Duration};
use tarpc::{
    serde_transport::tcp,
    server::{self, BaseChannel, Channel},
    tokio_serde::formats::Bincode,
};
use tokio::{net::TcpListener, sync::Mutex};

/// Serve a typed provider. `begin` must create an independent transaction
/// with a unique ID. Dropping this future closes all connections.
pub async fn serve<K, V, D, F>(
    listener: TcpListener,
    dictionary: Arc<D>,
    begin: F,
) -> io::Result<()>
where
    K: Ord + Serialize + DeserializeOwned + Send + Sync + 'static,
    V: PartialEq + Serialize + DeserializeOwned + Send + Sync + 'static,
    D: ReliableDictionary<K, V> + 'static,
    D::Transaction: 'static,
    F: Fn() -> Result<D::Transaction, D::Error> + Send + Sync + 'static,
{
    let begin = Arc::new(begin);
    tcp::listen_on(listener, Bincode::default)
        .await?
        .try_for_each_concurrent(None, |transport| {
            let dictionary = dictionary.clone();
            let begin = begin.clone();
            // Never resolve IDs across connections. Disconnect drops the
            // remaining transactions, invoking the provider's rollback.
            let transactions = Arc::new(Mutex::new(HashMap::new()));
            async move {
                transport.get_ref().set_nodelay(true)?;
                let service = server::serve(move |_, request| async move {
                    Ok(dispatch(&*dictionary, &*begin, &transactions, request).await)
                });
                BaseChannel::with_defaults(transport)
                    .execute(service)
                    .for_each_concurrent(None, |request| request)
                    .await;
                Ok(())
            }
        })
        .await
}

type Transactions<T> = Mutex<HashMap<i64, Arc<Mutex<Option<T>>>>>;

async fn dispatch<K, V, D, F>(
    dictionary: &D,
    begin: &F,
    transactions: &Transactions<D::Transaction>,
    request: Request<K, V>,
) -> Response<K, V>
where
    K: Ord + Send + Sync,
    V: PartialEq + Send + Sync,
    D: ReliableDictionary<K, V>,
    F: Fn() -> Result<D::Transaction, D::Error>,
{
    let token = CancellationToken::new();
    let _cancel_on_drop = token.clone().drop_guard();
    let options = |timeout: Option<Duration>| OperationOptions {
        timeout,
        cancellation: Some(token.clone()),
    };
    let backend = |e: D::Error| e.to_string();
    let (id, op, timeout) = match request {
        Request::Name => return Ok(Reply::Name(dictionary.name().to_owned())),
        Request::Clear(timeout) => {
            dictionary.clear(options(timeout)).await.map_err(backend)?;
            return Ok(Reply::Done);
        }
        Request::Begin => {
            let tx = begin().map_err(backend)?;
            let id = tx.transaction_id();
            let mut map = transactions.lock().await;
            if map.contains_key(&id) {
                return Err(format!("duplicate transaction ID {id}"));
            }
            map.insert(id, Arc::new(Mutex::new(Some(tx))));
            return Ok(Reply::Started(id));
        }
        Request::Transaction(id, op, timeout) => (id, op, timeout),
    };

    let missing = || format!("transaction {id} is not active");
    let slot = transactions
        .lock()
        .await
        .get(&id)
        .cloned()
        .ok_or_else(missing)?;
    let mut guard = slot.lock().await;
    if matches!(op, Operation::Abort | Operation::Commit) {
        let tx = guard.take().ok_or_else(missing)?;
        transactions.lock().await.remove(&id);
        if matches!(op, Operation::Abort) {
            tx.abort().map_err(backend)?;
            return Ok(Reply::Done);
        }
        return Ok(Reply::Committed(
            tx.commit().await.map_err(backend)?.sequence_number,
        ));
    }
    let tx = guard.as_mut().ok_or_else(missing)?;
    let opts = options(timeout);
    let lock = |update| {
        if update {
            LockMode::Update
        } else {
            LockMode::Default
        }
    };
    let reply = match op {
        Operation::Visibility => {
            Reply::Visibility(tx.visibility_sequence_number().await.map_err(backend)?)
        }
        Operation::Count => Reply::Count(dictionary.get_count(tx).await.map_err(backend)?),
        Operation::Add(k, v) => {
            dictionary.add(tx, k, v, opts).await.map_err(backend)?;
            Reply::Done
        }
        Operation::TryAdd(k, v) => {
            Reply::Bool(dictionary.try_add(tx, k, v, opts).await.map_err(backend)?)
        }
        Operation::Set(k, v) => {
            dictionary.set(tx, k, v, opts).await.map_err(backend)?;
            Reply::Done
        }
        Operation::Contains(k, update) => Reply::Bool(
            dictionary
                .contains_key(tx, &k, lock(update), opts)
                .await
                .map_err(backend)?,
        ),
        Operation::Get(k, update) => Reply::Value(
            dictionary
                .try_get_value(tx, &k, lock(update), opts)
                .await
                .map_err(backend)?,
        ),
        Operation::TryUpdate(k, v, expected) => Reply::Bool(
            dictionary
                .try_update(tx, &k, v, &expected, opts)
                .await
                .map_err(backend)?,
        ),
        Operation::Remove(k) => {
            Reply::Value(dictionary.try_remove(tx, &k, opts).await.map_err(backend)?)
        }
        Operation::Scan { after, limit } => {
            let filter = |k: &K| after.as_ref().is_none_or(|last| k > last);
            let entries = dictionary
                .create_enumerable(tx, Some(&filter), EnumerationMode::Ordered)
                .await
                .map_err(backend)?;
            Reply::Page(
                entries
                    .take(usize::from(limit))
                    .try_collect()
                    .await
                    .map_err(backend)?,
            )
        }
        Operation::Commit | Operation::Abort => unreachable!(),
    };
    Ok(reply)
}
