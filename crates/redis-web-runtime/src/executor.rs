use crate::redis::DatabasePoolRegistry;
use redis::aio::ConnectionLike;
use redis::cmd;
use redis::Value as RedisValue;
use redis_web_core::interfaces::{
    CommandExecutionError, CommandExecutor, ExecutableCommand, ExecutionFuture,
};
use std::sync::Arc;

/// Builds the Redis client command shared by all transports.
pub(crate) fn build_redis_command(request: &ExecutableCommand) -> redis::Cmd {
    let mut redis_command = cmd(request.command_name.as_str());
    for arg in &request.args {
        redis_command.arg(arg);
    }
    redis_command
}

/// Executes an already-normalized command on any async Redis connection.
pub(crate) async fn execute_redis_command<C: ConnectionLike>(
    connection: &mut C,
    request: &ExecutableCommand,
) -> Result<RedisValue, CommandExecutionError> {
    build_redis_command(request)
        .query_async(connection)
        .await
        .map_err(|error| CommandExecutionError::ExecutionFailed(error.to_string()))
}

/// Default Redis-backed executor for parsed Webdis requests.
pub(crate) struct RedisCommandExecutor {
    redis_pools: Arc<DatabasePoolRegistry>,
}

impl RedisCommandExecutor {
    pub(crate) fn new(redis_pools: Arc<DatabasePoolRegistry>) -> Self {
        Self { redis_pools }
    }
}

impl CommandExecutor for RedisCommandExecutor {
    fn execute<'a>(&'a self, request: &'a ExecutableCommand) -> ExecutionFuture<'a> {
        Box::pin(async move {
            let pool = self
                .redis_pools
                .pool_for_database(request.target_database)
                .await
                .map_err(|error| CommandExecutionError::ServiceUnavailable(error.to_string()))?;

            let mut connection = pool
                .get()
                .await
                .map_err(|error| CommandExecutionError::ServiceUnavailable(error.to_string()))?;

            execute_redis_command(&mut connection, request).await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use redis::RedisFuture;

    struct FailingConnection;

    impl ConnectionLike for FailingConnection {
        fn req_packed_command<'a>(
            &'a mut self,
            _cmd: &'a redis::Cmd,
        ) -> RedisFuture<'a, RedisValue> {
            Box::pin(async { Err(redis::RedisError::from((redis::ErrorKind::Io, "boom"))) })
        }

        fn req_packed_commands<'a>(
            &'a mut self,
            _cmd: &'a redis::Pipeline,
            _offset: usize,
            _count: usize,
        ) -> RedisFuture<'a, Vec<RedisValue>> {
            Box::pin(async { Err(redis::RedisError::from((redis::ErrorKind::Io, "boom"))) })
        }

        fn get_db(&self) -> i64 {
            0
        }
    }

    #[tokio::test]
    async fn execute_redis_command_maps_backend_errors() {
        let command =
            ExecutableCommand::from_name_and_args(0, "GET", vec![b"key".to_vec()]).unwrap();
        let error = execute_redis_command(&mut FailingConnection, &command)
            .await
            .expect_err("backend error should fail");
        assert!(matches!(error, CommandExecutionError::ExecutionFailed(_)));
        assert!(error.to_string().contains("boom"));
    }
}
