//! Backend abstraction so bridge handlers and policy can be tested without
//! a live Redis server.

use redis::Value;
use std::future::Future;
use std::pin::Pin;

pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// A connection that executes RESP commands, either pooled/shared or pinned
/// to a session.
pub trait Connection: Send {
    fn exec<'a>(&'a mut self, args: &'a [Vec<u8>]) -> BoxFut<'a, Result<Value, String>>;
    fn pipeline<'a>(
        &'a mut self,
        cmds: &'a [Vec<Vec<u8>>],
        atomic: bool,
    ) -> BoxFut<'a, Result<Vec<Value>, String>>;
}

/// A cluster node label with its address, for fan-out calls.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MasterNode {
    pub label: String,
    pub host: String,
    pub port: u16,
}

/// Resolves a server entry + db into a connection.
pub trait Backend: Send + Sync {
    /// Returns a dedicated connection for `(server_id, db)`, pinned to one
    /// caller (sessions). Connection-state commands such as `SELECT`/`MULTI`
    /// are safe here.
    fn connect<'a>(
        &'a self,
        server_id: &'a str,
        db: usize,
    ) -> BoxFut<'a, Result<Box<dyn Connection>, String>>;

    /// Returns a shared/pooled connection for `(server_id, db)`, used by
    /// callers that do not hold a session. Implementations may reuse a
    /// multiplexed connection; connection-state commands are refused by
    /// policy before they reach this.
    fn connect_shared<'a>(
        &'a self,
        server_id: &'a str,
        db: usize,
    ) -> BoxFut<'a, Result<Box<dyn Connection>, String>> {
        self.connect(server_id, db)
    }

    /// Returns a shared connection to one specific node of a server (cluster
    /// fan-out / node targeting). Defaults to `connect_shared` for backends
    /// that only expose one endpoint.
    fn connect_node<'a>(
        &'a self,
        server_id: &'a str,
        db: usize,
        _node: &'a MasterNode,
    ) -> BoxFut<'a, Result<Box<dyn Connection>, String>> {
        self.connect_shared(server_id, db)
    }

    /// Lists master nodes for a server (single entry for standalone servers).
    fn masters<'a>(&'a self, server_id: &'a str) -> BoxFut<'a, Result<Vec<MasterNode>, String>>;
}
