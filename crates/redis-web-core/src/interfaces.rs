use crate::request::{ParsedRequest, RequestParseError};
use redis::Value as RedisValue;
use std::future::Future;
use std::net::IpAddr;
use std::pin::Pin;

/// Input passed from an HTTP adapter to a request parser.
///
/// This keeps transport-specific extraction outside the parser while preserving
/// all request components needed to build a Redis command request.
pub struct ParseRequestInput<'a> {
    pub command_path: &'a str,
    pub params: &'a std::collections::HashMap<String, String>,
    pub default_database: u8,
    pub body: Option<&'a [u8]>,
    pub etag_enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutableCommand {
    pub target_database: u8,
    pub command_name: String,
    pub args: Vec<Vec<u8>>,
}

/// Error returned when raw transport parts cannot form an executable command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandBuildError {
    EmptyCommand,
}

impl std::fmt::Display for CommandBuildError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CommandBuildError::EmptyCommand => write!(f, "Empty command"),
        }
    }
}

impl std::error::Error for CommandBuildError {}

impl ExecutableCommand {
    /// Builds a command from raw RESP-style parts (`[command, args...]`).
    ///
    /// Rejects missing/empty command names so all transports share the same
    /// empty-command semantics.
    pub fn from_parts(target_database: u8, parts: Vec<Vec<u8>>) -> Result<Self, CommandBuildError> {
        let mut iter = parts.into_iter();
        let command_name = iter.next().ok_or(CommandBuildError::EmptyCommand)?;
        if command_name.is_empty() {
            return Err(CommandBuildError::EmptyCommand);
        }
        Ok(Self {
            target_database,
            command_name: String::from_utf8_lossy(&command_name).into_owned(),
            args: iter.collect(),
        })
    }

    /// Builds a command from an already-decoded command name and args.
    pub fn from_name_and_args(
        target_database: u8,
        command_name: impl Into<String>,
        args: Vec<Vec<u8>>,
    ) -> Result<Self, CommandBuildError> {
        let command_name = command_name.into();
        if command_name.is_empty() {
            return Err(CommandBuildError::EmptyCommand);
        }
        Ok(Self {
            target_database,
            command_name,
            args,
        })
    }
}

#[derive(Debug, Clone)]
pub struct AuthContext {
    /// Peer IP address, or `None` when the transport cannot determine it.
    /// A missing peer address never matches an IP-scoped ACL rule.
    pub client_ip: Option<IpAddr>,
    pub authorization: Option<String>,
}

pub type ExecutionFuture<'a> =
    Pin<Box<dyn Future<Output = Result<RedisValue, CommandExecutionError>> + Send + 'a>>;

/// Parser interface that turns transport-level input into a normalized request.
pub trait RequestParser: Send + Sync {
    fn parse(&self, input: ParseRequestInput<'_>) -> Result<ParsedRequest, RequestParseError>;
}

/// Executor interface that runs a normalized request against a backend.
pub trait CommandExecutor: Send + Sync {
    fn execute<'a>(&'a self, request: &'a ExecutableCommand) -> ExecutionFuture<'a>;
}

#[derive(Debug)]
pub enum CommandExecutionError {
    ServiceUnavailable(String),
    ExecutionFailed(String),
}

impl std::fmt::Display for CommandExecutionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CommandExecutionError::ServiceUnavailable(msg) => write!(f, "{msg}"),
            CommandExecutionError::ExecutionFailed(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for CommandExecutionError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn executable_command_from_parts_preserves_database_and_args() {
        let command = ExecutableCommand::from_parts(
            7,
            vec![b"SET".to_vec(), b"key".to_vec(), b"value".to_vec()],
        )
        .expect("valid command");
        assert_eq!(command.target_database, 7);
        assert_eq!(command.command_name, "SET");
        assert_eq!(command.args, vec![b"key".to_vec(), b"value".to_vec()]);
    }

    #[test]
    fn executable_command_rejects_empty_parts_and_empty_command_name() {
        assert_eq!(
            ExecutableCommand::from_parts(0, Vec::new()),
            Err(CommandBuildError::EmptyCommand)
        );
        assert_eq!(
            ExecutableCommand::from_parts(0, vec![Vec::new()]),
            Err(CommandBuildError::EmptyCommand)
        );
        assert_eq!(
            ExecutableCommand::from_name_and_args(0, "", Vec::new()),
            Err(CommandBuildError::EmptyCommand)
        );
    }

    #[test]
    fn executable_command_from_name_and_args_preserves_arguments() {
        let command = ExecutableCommand::from_name_and_args(3, "GET", vec![b"some-key".to_vec()])
            .expect("valid command");
        assert_eq!(command.target_database, 3);
        assert_eq!(command.command_name, "GET");
        assert_eq!(command.args, vec![b"some-key".to_vec()]);
    }
}
