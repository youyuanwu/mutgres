use futures_util::stream;
use mutgres::{
    CancellationToken, ChangeHandler, Commit, Entries, EnumerationMode, LockMode, OperationOptions,
    RebuildHandler, ReliableCollection, ReliableDictionary, ReliableState, Transaction,
};
use mutgres_rpc::{Client, Error, serve};
use std::{
    collections::BTreeMap,
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicI64, Ordering},
    },
    time::Duration,
};
use tokio::{net::TcpListener, sync::Notify};

type Data = BTreeMap<u32, String>;

#[derive(Default)]
struct Store {
    data: Mutex<Data>,
    next: AtomicI64,
    aborted: Notify,
    staged: Notify,
}

struct Tx {
    store: Arc<Store>,
    id: i64,
    data: Data,
}

impl Transaction for Tx {
    type Error = io::Error;

    fn transaction_id(&self) -> i64 {
        self.id
    }

    async fn visibility_sequence_number(&mut self) -> io::Result<i64> {
        Ok(41)
    }

    async fn commit(self) -> io::Result<Commit> {
        *self.store.data.lock().unwrap() = self.data;
        Ok(Commit {
            transaction_id: self.id,
            sequence_number: 42,
        })
    }

    fn abort(self) -> io::Result<()> {
        self.store.aborted.notify_one();
        Ok(())
    }
}

impl ReliableState for Store {
    fn name(&self) -> &str {
        "test"
    }
}

impl ReliableCollection for Store {
    type Error = io::Error;
    type Transaction = Tx;

    async fn get_count(&self, tx: &mut Tx) -> io::Result<u64> {
        Ok(tx.data.len() as u64)
    }

    async fn clear(&self, _: OperationOptions) -> io::Result<()> {
        self.data.lock().unwrap().clear();
        Ok(())
    }
}

impl ReliableDictionary<u32, String> for Store {
    type Subscription = ();

    async fn add(
        &self,
        tx: &mut Tx,
        key: u32,
        value: String,
        opts: OperationOptions,
    ) -> io::Result<()> {
        if !self.try_add(tx, key, value, opts).await? {
            return Err(io::Error::other("duplicate key"));
        }
        Ok(())
    }

    async fn try_add(
        &self,
        tx: &mut Tx,
        key: u32,
        value: String,
        _: OperationOptions,
    ) -> io::Result<bool> {
        if tx.data.contains_key(&key) {
            return Ok(false);
        }
        tx.data.insert(key, value);
        Ok(true)
    }

    async fn set(
        &self,
        tx: &mut Tx,
        key: u32,
        value: String,
        opts: OperationOptions,
    ) -> io::Result<()> {
        tx.data.insert(key, value);
        if key == 99 {
            assert_eq!(opts.timeout, Some(Duration::from_secs(5)));
            self.staged.notify_one();
            std::future::pending::<()>().await;
        }
        Ok(())
    }

    async fn add_or_update(
        &self,
        _: &mut Tx,
        _: u32,
        _: impl FnOnce(&u32) -> String + Send,
        _: impl FnOnce(&u32, &String) -> String + Send,
        _: OperationOptions,
    ) -> io::Result<String> {
        unreachable!("factories run on the client")
    }

    async fn get_or_add(
        &self,
        _: &mut Tx,
        _: u32,
        _: impl FnOnce(&u32) -> String + Send,
        _: OperationOptions,
    ) -> io::Result<String> {
        unreachable!("factories run on the client")
    }

    async fn contains_key(
        &self,
        tx: &mut Tx,
        key: &u32,
        _: LockMode,
        _: OperationOptions,
    ) -> io::Result<bool> {
        Ok(tx.data.contains_key(key))
    }

    async fn try_get_value(
        &self,
        tx: &mut Tx,
        key: &u32,
        lock: LockMode,
        opts: OperationOptions,
    ) -> io::Result<Option<String>> {
        assert_eq!(lock, LockMode::Update);
        assert!(opts.cancellation.is_some());
        Ok(tx.data.get(key).cloned())
    }

    async fn try_update(
        &self,
        tx: &mut Tx,
        key: &u32,
        new: String,
        expected: &String,
        _: OperationOptions,
    ) -> io::Result<bool> {
        if tx.data.get(key) != Some(expected) {
            return Ok(false);
        }
        tx.data.insert(*key, new);
        Ok(true)
    }

    async fn try_remove(
        &self,
        tx: &mut Tx,
        key: &u32,
        _: OperationOptions,
    ) -> io::Result<Option<String>> {
        Ok(tx.data.remove(key))
    }

    async fn create_enumerable<'a>(
        &'a self,
        tx: &'a mut Tx,
        filter: Option<&'a (dyn Fn(&u32) -> bool + Sync)>,
        mode: EnumerationMode,
    ) -> io::Result<Entries<'a, u32, String, Self::Error>> {
        assert_eq!(mode, EnumerationMode::Ordered);
        let entries = tx
            .data
            .iter()
            .filter(move |(k, _)| filter.is_none_or(|f| f(k)))
            .map(|(&k, v)| Ok((k, v.clone())));
        Ok(Box::pin(stream::iter(entries)))
    }

    fn subscribe(&self, _: impl ChangeHandler<u32, String> + 'static) {
        unreachable!()
    }
    fn set_rebuild_handler(&self, _: impl RebuildHandler<u32, String, io::Error> + 'static) {
        unreachable!()
    }
    fn clear_rebuild_handler(&self) {
        unreachable!()
    }
}

async fn connect() -> (Client<u32, String>, Arc<Store>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let store = Arc::new(Store::default());
    let provider = store.clone();
    tokio::spawn(serve(listener, store.clone(), move || {
        Ok(Tx {
            id: provider.next.fetch_add(1, Ordering::Relaxed),
            data: provider.data.lock().unwrap().clone(),
            store: provider.clone(),
        })
    }));
    (Client::connect(addr).await.unwrap(), store)
}

#[tokio::test]
async fn typed_round_trip() -> Result<(), Error> {
    let (client, _) = connect().await;
    assert_eq!(client.name(), "test");
    let mut tx = client.begin_transaction().await?;
    let id = tx.transaction_id();
    assert_eq!(tx.visibility_sequence_number().await?, 41);
    let opts = OperationOptions::default;
    tx.add(3, "three".into(), opts()).await?;
    assert!(!tx.try_add(3, "other".into(), opts()).await?);
    assert!(
        matches!(tx.add(3, "duplicate".into(), opts()).await, Err(Error::Backend(e)) if e == "duplicate key")
    );
    assert_eq!(tx.get_or_add(3, |_| panic!(), opts()).await?, "three");
    assert_eq!(
        tx.add_or_update(3, |_| panic!(), |_, v| v.to_uppercase(), opts())
            .await?,
        "THREE"
    );
    assert_eq!(
        tx.get_or_add(1, |k| format!("key{k}"), opts()).await?,
        "key1"
    );
    assert!(
        !tx.try_update(&1, "bad".into(), &"other".into(), opts())
            .await?
    );
    assert!(
        tx.try_update(&1, "one".into(), &"key1".into(), opts())
            .await?
    );
    assert_eq!(
        tx.commit().await?,
        Commit {
            transaction_id: id,
            sequence_number: 42
        }
    );

    let mut tx = client.begin_transaction().await?;
    assert_eq!(tx.get_count().await?, 2);
    assert_eq!(
        tx.scan(None, 1.try_into().unwrap()).await?,
        [(1, "one".into())]
    );
    assert_eq!(
        tx.scan(Some(1), 1.try_into().unwrap()).await?,
        [(3, "THREE".into())]
    );
    assert_eq!(tx.try_remove(&1, opts()).await?, Some("one".into()));
    assert_eq!(tx.try_remove(&1, opts()).await?, None);
    tx.abort().await?;
    assert_eq!(client.begin_transaction().await?.get_count().await?, 2);
    client.clear(opts()).await?;
    assert_eq!(client.begin_transaction().await?.get_count().await?, 0);
    Ok(())
}

#[tokio::test]
async fn transactions_are_independent_and_drop_requests_rollback() -> Result<(), Error> {
    let (client, store) = connect().await;
    let (mut first, mut second) =
        tokio::try_join!(client.begin_transaction(), client.begin_transaction())?;
    first.set(7, "pending".into(), Default::default()).await?;
    let token = CancellationToken::new();
    token.cancel();
    let options = OperationOptions {
        cancellation: Some(token),
        timeout: None,
    };
    assert!(matches!(
        second.set(7, "cancelled".into(), options).await,
        Err(Error::Cancelled)
    ));
    assert!(
        !second
            .contains_key(&7, LockMode::Default, Default::default())
            .await?
    );
    drop(first);
    tokio::time::timeout(Duration::from_secs(2), store.aborted.notified())
        .await
        .unwrap();
    second.abort().await
}

#[tokio::test]
async fn cancelling_an_in_flight_write_prevents_commit() -> Result<(), Error> {
    let (client, store) = connect().await;
    let mut tx = client.begin_transaction().await?;
    let token = CancellationToken::new();
    let options = OperationOptions {
        timeout: Some(Duration::from_secs(5)),
        cancellation: Some(token.clone()),
    };
    let (result, ()) = tokio::join!(tx.set(99, "pending".into(), options), async {
        tokio::time::timeout(Duration::from_secs(2), store.staged.notified())
            .await
            .unwrap();
        token.cancel();
    });
    assert!(matches!(result, Err(Error::Cancelled)));
    assert!(matches!(tx.commit().await, Err(Error::Interrupted)));
    tokio::time::timeout(Duration::from_secs(2), store.aborted.notified())
        .await
        .unwrap();
    assert!(store.data.lock().unwrap().is_empty());
    Ok(())
}
