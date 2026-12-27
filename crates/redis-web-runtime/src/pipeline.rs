use crate::handler::AppState;
use axum::http::{header, HeaderMap};
use redis::Value as RedisValue;
use redis_web_core::acl::Acl;
use redis_web_core::interfaces::{
    AuthContext, CommandExecutionError, CommandExecutor, ExecutableCommand,
};
use std::net::IpAddr;

/// Error returned by the shared authorization/execution pipeline.
#[derive(Debug)]
pub(crate) enum CommandPipelineError {
    Forbidden,
    Execution(CommandExecutionError),
}

/// Shared ACL + executor pipeline used by every transport.
pub(crate) struct CommandPipeline<'a> {
    acl: &'a Acl,
    executor: &'a dyn CommandExecutor,
}

impl<'a> CommandPipeline<'a> {
    pub(crate) fn new(acl: &'a Acl, executor: &'a dyn CommandExecutor) -> Self {
        Self { acl, executor }
    }

    pub(crate) fn from_state(state: &'a AppState) -> Self {
        Self::new(&state.acl, state.command_executor.as_ref())
    }

    /// Authorizes a command name or synthetic transport action.
    pub(crate) fn authorize_command_name(
        &self,
        auth: &AuthContext,
        command_name: &str,
    ) -> Result<(), CommandPipelineError> {
        if self.acl.check_auth(auth, command_name) {
            Ok(())
        } else {
            Err(CommandPipelineError::Forbidden)
        }
    }

    pub(crate) fn authorize(
        &self,
        auth: &AuthContext,
        command: &ExecutableCommand,
    ) -> Result<(), CommandPipelineError> {
        self.authorize_command_name(auth, &command.command_name)
    }

    /// Authorizes and executes a normalized command via the shared executor.
    pub(crate) async fn execute(
        &self,
        auth: &AuthContext,
        command: &ExecutableCommand,
    ) -> Result<RedisValue, CommandPipelineError> {
        self.authorize(auth, command)?;
        self.executor
            .execute(command)
            .await
            .map_err(CommandPipelineError::Execution)
    }
}

/// Extracts the peer IP and `Authorization` header into a shared auth context.
pub(crate) fn auth_context_from_headers(
    client_ip: Option<IpAddr>,
    headers: &HeaderMap,
) -> AuthContext {
    AuthContext {
        client_ip,
        authorization: headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use redis_web_core::config::AclConfig;
    use redis_web_core::interfaces::ExecutionFuture;
    use std::sync::Mutex;

    #[derive(Clone, Copy)]
    enum Mode {
        Success,
        Unavailable,
        Failed,
    }

    struct FakeExecutor {
        mode: Mode,
        seen: Mutex<Vec<ExecutableCommand>>,
    }

    impl FakeExecutor {
        fn new(mode: Mode) -> Self {
            Self {
                mode,
                seen: Mutex::new(Vec::new()),
            }
        }

        fn seen(&self) -> Vec<ExecutableCommand> {
            self.seen.lock().unwrap().clone()
        }
    }

    impl CommandExecutor for FakeExecutor {
        fn execute<'a>(&'a self, request: &'a ExecutableCommand) -> ExecutionFuture<'a> {
            Box::pin(async move {
                self.seen.lock().unwrap().push(request.clone());
                match self.mode {
                    Mode::Success => Ok(RedisValue::SimpleString("OK".to_string())),
                    Mode::Unavailable => Err(CommandExecutionError::ServiceUnavailable(
                        "unavailable".to_string(),
                    )),
                    Mode::Failed => {
                        Err(CommandExecutionError::ExecutionFailed("failed".to_string()))
                    }
                }
            })
        }
    }

    fn acl_disabling(disabled: &str) -> Acl {
        Acl::new(Some(vec![AclConfig {
            http_basic_auth: None,
            ip: None,
            enabled: None,
            disabled: Some(vec![disabled.to_string()]),
        }]))
        .unwrap()
    }

    fn auth() -> AuthContext {
        AuthContext {
            client_ip: Some(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)),
            authorization: None,
        }
    }

    #[tokio::test]
    async fn pipeline_denies_before_executor() {
        let acl = acl_disabling("FLUSHALL");
        let executor = FakeExecutor::new(Mode::Success);
        let pipeline = CommandPipeline::new(&acl, &executor);
        let command = ExecutableCommand::from_parts(2, vec![b"FLUSHALL".to_vec()]).unwrap();

        let result = pipeline.execute(&auth(), &command).await;
        assert!(matches!(result, Err(CommandPipelineError::Forbidden)));
        assert!(
            executor.seen().is_empty(),
            "denied command must not reach the executor"
        );
    }

    #[tokio::test]
    async fn pipeline_forwards_database_and_args_to_executor() {
        let acl = Acl::new(None).unwrap();
        let executor = FakeExecutor::new(Mode::Success);
        let pipeline = CommandPipeline::new(&acl, &executor);
        let command = ExecutableCommand::from_parts(
            9,
            vec![b"SET".to_vec(), b"key".to_vec(), b"value".to_vec()],
        )
        .unwrap();

        let value = pipeline.execute(&auth(), &command).await.unwrap();
        assert_eq!(value, RedisValue::SimpleString("OK".to_string()));
        assert_eq!(executor.seen(), vec![command]);
    }

    #[tokio::test]
    async fn pipeline_preserves_execution_error_kinds() {
        let acl = Acl::new(None).unwrap();
        let command = ExecutableCommand::from_parts(0, vec![b"PING".to_vec()]).unwrap();

        let unavailable = FakeExecutor::new(Mode::Unavailable);
        let result = CommandPipeline::new(&acl, &unavailable)
            .execute(&auth(), &command)
            .await;
        assert!(matches!(
            result,
            Err(CommandPipelineError::Execution(
                CommandExecutionError::ServiceUnavailable(_)
            ))
        ));

        let failed = FakeExecutor::new(Mode::Failed);
        let result = CommandPipeline::new(&acl, &failed)
            .execute(&auth(), &command)
            .await;
        assert!(matches!(
            result,
            Err(CommandPipelineError::Execution(
                CommandExecutionError::ExecutionFailed(_)
            ))
        ));
    }
}
