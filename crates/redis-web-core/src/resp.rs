//! RESP (Redis Serialization Protocol) parser and formatter.
//!
//! This module provides utilities to convert Redis values back to RESP frames
//! and to parse incoming raw RESP commands from a byte buffer.

use redis::Value;
use std::io::{BufRead, Cursor, Read};

/// Maximum number of arguments accepted in a single RESP command.
const MAX_ARRAY_LEN: usize = 1024;
/// Maximum accepted length of a single RESP bulk string.
const MAX_BULK_LEN: usize = 128 * 1024 * 1024;

/// Errors that can occur during RESP parsing.
#[derive(Debug)]
pub enum RespError {
    /// The input data does not follow the RESP format.
    InvalidFormat,
    /// The input data is incomplete (e.g., missing CRLF or expected bulk data).
    Incomplete,
    /// An underlying I/O error occurred.
    Io(std::io::Error),
}

/// Converts a `redis::Value` into its RESP byte representation.
///
/// This is used to send Redis responses back to the client over a raw WebSocket.
pub fn value_to_resp(v: &Value) -> Vec<u8> {
    match v {
        Value::Nil => b"$-1\r\n".to_vec(),
        Value::Int(i) => format!(":{}\r\n", i).into_bytes(),
        Value::BulkString(bytes) => {
            let mut res = format!("${}\r\n", bytes.len()).into_bytes();
            res.extend_from_slice(bytes);
            res.extend_from_slice(b"\r\n");
            res
        }
        Value::Array(items) => {
            let mut res = format!("*{}\r\n", items.len()).into_bytes();
            for item in items {
                res.extend_from_slice(&value_to_resp(item));
            }
            res
        }
        Value::SimpleString(s) => format!("+{}\r\n", s).into_bytes(),
        Value::Okay => b"+OK\r\n".to_vec(),
        _ => b"-ERR Unsupported RESP3 type\r\n".to_vec(),
    }
}

/// Parses a RESP command (Array of Bulk Strings) from a byte buffer.
///
/// Returns `Ok(Some((args, consumed)))` if a full command was parsed,
/// where `args` is a list of arguments (command name and params) and `consumed`
/// is the number of bytes read from the buffer.
///
/// Returns `Ok(None)` if more data is needed to complete the command.
pub type ParsedCommandResult = Result<Option<(Vec<Vec<u8>>, usize)>, RespError>;

pub fn parse_command(buffer: &[u8]) -> ParsedCommandResult {
    let mut cursor = Cursor::new(buffer);
    let mut line = String::new();

    // Read the array header (e.g., "*3\r\n")
    if cursor.read_line(&mut line).map_err(RespError::Io)? == 0 {
        return Ok(None);
    }

    if !line.starts_with('*') {
        // We only support the RESP Array format for commands on the raw endpoint.
        return Err(RespError::InvalidFormat);
    }

    // Parse number of arguments in the array
    let count: usize = line[1..]
        .trim()
        .parse()
        .map_err(|_| RespError::InvalidFormat)?;
    if count > MAX_ARRAY_LEN {
        return Err(RespError::InvalidFormat);
    }
    // Do not preallocate from the untrusted argument count.
    let mut args = Vec::new();

    // Parse each Bulk String argument
    for _ in 0..count {
        line.clear();
        // Read bulk string length header (e.g., "$5\r\n")
        if cursor.read_line(&mut line).map_err(RespError::Io)? == 0 {
            return Ok(None);
        }
        if !line.starts_with('$') {
            return Err(RespError::InvalidFormat);
        }
        let len: usize = line[1..]
            .trim()
            .parse()
            .map_err(|_| RespError::InvalidFormat)?;
        if len > MAX_BULK_LEN {
            return Err(RespError::InvalidFormat);
        }

        // Only allocate once the complete payload is present in the buffer, so
        // the allocation is bounded by bytes actually received.
        let needed = len.checked_add(2).ok_or(RespError::InvalidFormat)?;
        let remaining = buffer.len().saturating_sub(cursor.position() as usize);
        if remaining < needed {
            return Ok(None); // Incomplete bulk string
        }

        // Read the actual data
        let mut arg = vec![0u8; len];
        if cursor.read_exact(&mut arg).is_err() {
            return Ok(None); // Incomplete bulk string
        }

        // Consume the trailing CRLF
        let mut crlf = [0u8; 2];
        if cursor.read_exact(&mut crlf).is_err() {
            return Ok(None);
        }
        if &crlf != b"\r\n" {
            return Err(RespError::InvalidFormat);
        }

        args.push(arg);
    }

    // Return the parsed arguments and the total bytes consumed
    Ok(Some((args, cursor.position() as usize)))
}

/// Result of attempting to pull one complete RESP command off a stream buffer.
#[derive(Debug, PartialEq, Eq)]
pub enum ParsedCommand {
    Command(Vec<Vec<u8>>),
    NeedMore,
    Invalid,
}

/// Parses and consumes the next complete RESP command from `buffer`.
pub fn parse_next_command(buffer: &mut Vec<u8>) -> ParsedCommand {
    match parse_command(buffer.as_slice()) {
        Ok(Some((args, consumed))) => {
            buffer.drain(..consumed);
            ParsedCommand::Command(args)
        }
        Ok(None) => ParsedCommand::NeedMore,
        Err(_) => ParsedCommand::Invalid,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_value_to_resp() {
        assert_eq!(value_to_resp(&Value::Okay), b"+OK\r\n");
        assert_eq!(value_to_resp(&Value::Int(42)), b":42\r\n");
        assert_eq!(
            value_to_resp(&Value::BulkString(b"hello".to_vec())),
            b"$5\r\nhello\r\n"
        );
        assert_eq!(
            value_to_resp(&Value::Array(vec![Value::Int(1), Value::Okay])),
            b"*2\r\n:1\r\n+OK\r\n"
        );
    }

    #[test]
    fn test_parse_command() {
        let input = b"*2\r\n$3\r\nGET\r\n$4\r\nNAME\r\n";
        let (args, consumed) = parse_command(input).unwrap().unwrap();
        assert_eq!(args, vec![b"GET".to_vec(), b"NAME".to_vec()]);
        assert_eq!(consumed, input.len());
    }

    #[test]
    fn test_parse_incomplete() {
        let input = b"*2\r\n$3\r\nGET\r\n";
        assert!(parse_command(input).unwrap().is_none());
    }

    #[test]
    fn test_parse_rejects_huge_bulk_length() {
        let input = b"*1\r\n$9999999999\r\n";
        assert!(matches!(
            parse_command(input),
            Err(RespError::InvalidFormat)
        ));
    }

    #[test]
    fn test_parse_rejects_u64_max_bulk_length() {
        let input = b"*1\r\n$18446744073709551615\r\n";
        assert!(matches!(
            parse_command(input),
            Err(RespError::InvalidFormat)
        ));
    }

    #[test]
    fn test_parse_rejects_huge_array_count() {
        let input = b"*999999999\r\n";
        assert!(matches!(
            parse_command(input),
            Err(RespError::InvalidFormat)
        ));
    }

    #[test]
    fn test_parse_incomplete_bulk_within_limit_does_not_allocate() {
        let input = b"*1\r\n$1000000\r\nshort";
        assert!(parse_command(input).unwrap().is_none());
    }

    #[test]
    fn test_parse_next_command_consumes_only_one_frame() {
        let mut buffer = b"*1\r\n$4\r\nPING\r\n*1\r\n$4\r\nECHO\r\n".to_vec();
        assert_eq!(
            parse_next_command(&mut buffer),
            ParsedCommand::Command(vec![b"PING".to_vec()])
        );
        assert_eq!(
            parse_next_command(&mut buffer),
            ParsedCommand::Command(vec![b"ECHO".to_vec()])
        );
        assert!(buffer.is_empty());
        assert_eq!(parse_next_command(&mut buffer), ParsedCommand::NeedMore);
    }
}
