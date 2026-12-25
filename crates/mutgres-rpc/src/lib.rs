//! Typed tarpc over TCP. Each listener exposes one [`mutgres::ReliableDictionary`].
//! Both endpoints must agree on the Serde key and value types and protocol version.
//! The transport is plaintext; use only on trusted networks.
//!
//! ```no_run
//! use mutgres::{LockMode, ReliableDictionary};
//! use mutgres_rpc::{Client, serve};
//! use std::sync::Arc;
//! use tokio::net::TcpListener;
//!
//! async fn example<D>(dictionary: Arc<D>, begin: fn() -> Result<D::Transaction, D::Error>)
//!     -> Result<(), mutgres_rpc::Error>
//! where
//!     D: ReliableDictionary<String, u64> + 'static,
//!     D::Transaction: 'static,
//! {
//!     let listener = TcpListener::bind("127.0.0.1:0").await?;
//!     let addr = listener.local_addr()?;
//!     let server = tokio::spawn(serve(listener, dictionary, begin));
//!     let client = Client::<String, u64>::connect(addr).await?;
//!     let mut tx = client.begin_transaction().await?;
//!     tx.set("visits".into(), 1, Default::default()).await?;
//!     let visits = tx.try_get_value(&"visits".into(), LockMode::Default, Default::default()).await?;
//!     assert_eq!(visits, Some(1));
//!     tx.commit().await?;
//!     server.abort();
//!     Ok(())
//! }
//! ```
//!
//! Remote transactions expose async abort and borrow themselves exclusively for
//! each operation. Notifications and rebuild handlers stay on the provider.

mod client;
mod server;

pub use client::{Client, RemoteTransaction};
pub use server::serve;

use serde::{Deserialize, Serialize};
use std::time::Duration;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Rpc(#[from] tarpc::client::RpcError),
    #[error("dictionary: {0}")]
    Backend(String),
    #[error("operation cancelled")]
    Cancelled,
    #[error("an interrupted operation has an unknown outcome; abort the transaction")]
    Interrupted,
    #[error("operation timeout is out of range")]
    InvalidTimeout,
    #[error("unexpected dictionary RPC response")]
    UnexpectedResponse,
}

// Using tarpc's generic channel directly keeps K and V typed through the
// transport, without serializing each key and value into a second buffer.
#[derive(Serialize, Deserialize)]
enum Request<K, V> {
    Name,
    Begin,
    Clear(Option<Duration>),
    Transaction(i64, Operation<K, V>, Option<Duration>),
}

#[derive(Serialize, Deserialize)]
enum Operation<K, V> {
    Commit,
    Abort,
    Visibility,
    Count,
    Add(K, V),
    TryAdd(K, V),
    Set(K, V),
    Contains(K, bool),
    Get(K, bool),
    TryUpdate(K, V, V),
    Remove(K),
    Scan { after: Option<K>, limit: u16 },
}

impl<K, V> tarpc::RequestName for Request<K, V> {
    fn name(&self) -> &str {
        match self {
            Self::Name => "name",
            Self::Begin => "begin",
            Self::Clear(_) => "clear",
            Self::Transaction(_, op, _) => match op {
                Operation::Commit => "commit",
                Operation::Abort => "abort",
                Operation::Visibility => "visibility_sequence_number",
                Operation::Count => "get_count",
                Operation::Add(..) => "add",
                Operation::TryAdd(..) => "try_add",
                Operation::Set(..) => "set",
                Operation::Contains(..) => "contains_key",
                Operation::Get(..) => "try_get_value",
                Operation::TryUpdate(..) => "try_update",
                Operation::Remove(..) => "try_remove",
                Operation::Scan { .. } => "scan",
            },
        }
    }
}

#[derive(Serialize, Deserialize)]
enum Reply<K, V> {
    Name(String),
    Started(i64),
    Committed(i64),
    Visibility(i64),
    Count(u64),
    Done,
    Bool(bool),
    Value(Option<V>),
    Page(Vec<(K, V)>),
}

type Response<K, V> = Result<Reply<K, V>, String>;
