use crate::{Error, Operation, Reply, Request, Response};
use mutgres::{Commit, LockMode, OperationOptions, ReliableState};
use serde::{Serialize, de::DeserializeOwned};
use std::{num::NonZeroU16, time::Instant};
use tarpc::{client, context, serde_transport::tcp, tokio_serde::formats::Bincode};
use tokio::{net::ToSocketAddrs, runtime::Handle};

type Channel<K, V> = client::Channel<Request<K, V>, Response<K, V>>;

/// A single multiplexed TCP connection to a typed dictionary.
pub struct Client<K, V> {
    channel: Channel<K, V>,
    name: String,
}

impl<K: Send, V: Send> ReliableState for Client<K, V> {
    fn name(&self) -> &str {
        &self.name
    }
}

impl<K, V> Client<K, V>
where
    K: Serialize + DeserializeOwned + Send + 'static,
    V: Serialize + DeserializeOwned + Send + 'static,
{
    pub async fn connect(addr: impl ToSocketAddrs) -> Result<Self, Error> {
        let transport = tcp::connect(addr, Bincode::default).await?;
        transport.get_ref().set_nodelay(true)?;
        let channel = client::new(client::Config::default(), transport).spawn();
        match call(&channel, Request::Name, Default::default()).await? {
            Reply::Name(name) => Ok(Self { channel, name }),
            _ => Err(Error::UnexpectedResponse),
        }
    }

    pub async fn begin_transaction(&self) -> Result<RemoteTransaction<K, V>, Error> {
        match call(&self.channel, Request::Begin, Default::default()).await? {
            Reply::Started(id) => Ok(RemoteTransaction {
                id,
                channel: self.channel.clone(),
                runtime: Handle::current(),
                state: State::Active,
            }),
            _ => Err(Error::UnexpectedResponse),
        }
    }

    pub async fn clear(&self, options: OperationOptions) -> Result<(), Error> {
        call(&self.channel, Request::Clear(options.timeout), options)
            .await?
            .done()
    }
}

async fn call<K, V>(
    channel: &Channel<K, V>,
    request: Request<K, V>,
    options: OperationOptions,
) -> Result<Reply<K, V>, Error> {
    let mut ctx = context::current();
    if let Some(timeout) = options.timeout {
        if timeout.is_zero() {
            return Err(Error::Rpc(client::RpcError::DeadlineExceeded));
        }
        ctx.deadline = Instant::now()
            .checked_add(timeout)
            .ok_or(Error::InvalidTimeout)?;
    }
    let response = channel.call(ctx, request);
    let result = if let Some(token) = options.cancellation {
        tokio::select! {
            biased;
            _ = token.cancelled() => return Err(Error::Cancelled),
            result = response => result?,
        }
    } else {
        response.await?
    };
    result.map_err(Error::Backend)
}

impl<K, V> Reply<K, V> {
    fn done(self) -> Result<(), Error> {
        match self {
            Self::Done => Ok(()),
            _ => Err(Error::UnexpectedResponse),
        }
    }

    fn boolean(self) -> Result<bool, Error> {
        match self {
            Self::Bool(value) => Ok(value),
            _ => Err(Error::UnexpectedResponse),
        }
    }

    fn value(self) -> Result<Option<V>, Error> {
        match self {
            Self::Value(value) => Ok(value),
            _ => Err(Error::UnexpectedResponse),
        }
    }
}

enum State {
    Active,
    Interrupted,
    Finished,
}

/// A connection-scoped transaction. Await [`Self::abort`] for confirmed
/// rollback; dropping the handle requests rollback on a best-effort basis.
/// After an interrupted RPC, only abort is safe. A lost commit response
/// does not establish whether the transaction committed.
#[must_use = "commit or abort the transaction"]
pub struct RemoteTransaction<K: Send + 'static, V: Send + 'static> {
    id: i64,
    channel: Channel<K, V>,
    runtime: Handle,
    state: State,
}

impl<K: Send + 'static, V: Send + 'static> Drop for RemoteTransaction<K, V> {
    fn drop(&mut self) {
        if !matches!(self.state, State::Finished) {
            let channel = self.channel.clone();
            let id = self.id;
            self.runtime.spawn(async move {
                let request = Request::Transaction(id, Operation::Abort, None);
                if let Err(error) = call(&channel, request, Default::default())
                    .await
                    .and_then(Reply::done)
                {
                    tracing::warn!(id, %error, "failed to abort dropped transaction");
                }
            });
        }
    }
}

impl<K: Send + 'static, V: Send + 'static> RemoteTransaction<K, V> {
    pub fn transaction_id(&self) -> i64 {
        self.id
    }

    async fn execute(
        &mut self,
        op: Operation<K, V>,
        options: OperationOptions,
    ) -> Result<Reply<K, V>, Error> {
        if matches!(self.state, State::Interrupted) && !matches!(op, Operation::Abort) {
            return Err(Error::Interrupted);
        }
        if options
            .cancellation
            .as_ref()
            .is_some_and(|token| token.is_cancelled())
        {
            return Err(Error::Cancelled);
        }
        let terminal = matches!(op, Operation::Commit | Operation::Abort);
        let request = Request::Transaction(self.id, op, options.timeout);
        // A caller can drop the future after the provider has staged a write.
        self.state = State::Interrupted;
        let result = call(&self.channel, request, options).await;
        if matches!(result, Ok(_) | Err(Error::Backend(_))) {
            self.state = if terminal {
                State::Finished
            } else {
                State::Active
            };
        }
        result
    }

    pub async fn commit(mut self) -> Result<Commit, Error> {
        let result = self.execute(Operation::Commit, Default::default()).await?;
        match result {
            Reply::Committed(sequence_number) => Ok(Commit {
                transaction_id: self.id,
                sequence_number,
            }),
            _ => Err(Error::UnexpectedResponse),
        }
    }

    pub async fn abort(mut self) -> Result<(), Error> {
        self.execute(Operation::Abort, Default::default())
            .await?
            .done()
    }

    pub async fn visibility_sequence_number(&mut self) -> Result<i64, Error> {
        match self
            .execute(Operation::Visibility, Default::default())
            .await?
        {
            Reply::Visibility(sequence) => Ok(sequence),
            _ => Err(Error::UnexpectedResponse),
        }
    }

    pub async fn get_count(&mut self) -> Result<u64, Error> {
        match self.execute(Operation::Count, Default::default()).await? {
            Reply::Count(count) => Ok(count),
            _ => Err(Error::UnexpectedResponse),
        }
    }

    pub async fn add(&mut self, key: K, value: V, options: OperationOptions) -> Result<(), Error> {
        self.execute(Operation::Add(key, value), options)
            .await?
            .done()
    }

    pub async fn try_add(
        &mut self,
        key: K,
        value: V,
        options: OperationOptions,
    ) -> Result<bool, Error> {
        self.execute(Operation::TryAdd(key, value), options)
            .await?
            .boolean()
    }

    pub async fn set(&mut self, key: K, value: V, options: OperationOptions) -> Result<(), Error> {
        self.execute(Operation::Set(key, value), options)
            .await?
            .done()
    }

    /// Run the factory locally while the provider holds the transaction's
    /// update lock. A conflicting insert fails rather than overwriting a value.
    pub async fn get_or_add(
        &mut self,
        key: K,
        add: impl FnOnce(&K) -> V + Send,
        options: OperationOptions,
    ) -> Result<V, Error>
    where
        K: Clone,
        V: Clone,
    {
        self.upsert(key, add, None::<fn(&K, &V) -> V>, options)
            .await
    }

    /// Like [`Self::get_or_add`], but replace an existing value using `update`.
    pub async fn add_or_update(
        &mut self,
        key: K,
        add: impl FnOnce(&K) -> V + Send,
        update: impl FnOnce(&K, &V) -> V + Send,
        options: OperationOptions,
    ) -> Result<V, Error>
    where
        K: Clone,
        V: Clone,
    {
        self.upsert(key, add, Some(update), options).await
    }

    async fn upsert(
        &mut self,
        key: K,
        add: impl FnOnce(&K) -> V + Send,
        update: Option<impl FnOnce(&K, &V) -> V + Send>,
        mut options: OperationOptions,
    ) -> Result<V, Error>
    where
        K: Clone,
        V: Clone,
    {
        let start = Instant::now();
        let old = self
            .try_get_value(&key, LockMode::Update, options.clone())
            .await?;
        let (value, insert) = match (old, update) {
            (Some(value), None) => return Ok(value),
            (Some(value), Some(update)) => (update(&key, &value), false),
            (None, _) => (add(&key), true),
        };
        options.timeout = options
            .timeout
            .map(|limit| limit.saturating_sub(start.elapsed()));
        if insert {
            self.add(key, value.clone(), options).await?;
        } else {
            self.set(key, value.clone(), options).await?;
        }
        Ok(value)
    }

    pub async fn contains_key(
        &mut self,
        key: &K,
        lock: LockMode,
        options: OperationOptions,
    ) -> Result<bool, Error>
    where
        K: Clone,
    {
        self.execute(
            Operation::Contains(key.clone(), lock == LockMode::Update),
            options,
        )
        .await?
        .boolean()
    }

    pub async fn try_get_value(
        &mut self,
        key: &K,
        lock: LockMode,
        options: OperationOptions,
    ) -> Result<Option<V>, Error>
    where
        K: Clone,
    {
        self.execute(
            Operation::Get(key.clone(), lock == LockMode::Update),
            options,
        )
        .await?
        .value()
    }

    pub async fn try_update(
        &mut self,
        key: &K,
        new_value: V,
        comparison_value: &V,
        options: OperationOptions,
    ) -> Result<bool, Error>
    where
        K: Clone,
        V: Clone,
    {
        self.execute(
            Operation::TryUpdate(key.clone(), new_value, comparison_value.clone()),
            options,
        )
        .await?
        .boolean()
    }

    pub async fn try_remove(
        &mut self,
        key: &K,
        options: OperationOptions,
    ) -> Result<Option<V>, Error>
    where
        K: Clone,
    {
        self.execute(Operation::Remove(key.clone()), options)
            .await?
            .value()
    }

    /// Read a bounded page in ascending key order, excluding `after`.
    pub async fn scan(
        &mut self,
        after: Option<K>,
        limit: NonZeroU16,
    ) -> Result<Vec<(K, V)>, Error> {
        match self
            .execute(
                Operation::Scan {
                    after,
                    limit: limit.get(),
                },
                Default::default(),
            )
            .await?
        {
            Reply::Page(entries) => Ok(entries),
            _ => Err(Error::UnexpectedResponse),
        }
    }
}
