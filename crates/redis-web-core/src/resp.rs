//! RESP (Redis Serialization Protocol) parser and encoder.
//!
//! This module provides utilities to convert Redis values back to RESP frames,
//! encode commands as RESP arrays, and parse incoming raw RESP commands from a
//! byte buffer without allocating from attacker-claimed lengths.

use redis::Value;
use std::io::{BufRead, Cursor, Read};

/// Default maximum number of arguments accepted in a single RESP command.
pub const MAX_COMMAND_ARGS: usize = 1024;
/// Default maximum length of a single bulk string argument (64 MiB).
pub const DEFAULT_MAX_BULK_LEN: usize = 64 * 1024 * 1024;
/// Maximum header line length accepted while parsing a command.
const MAX_HEADER_LINE: usize = 64;

/// Errors that can occur during RESP parsing.
#[derive(Debug)]
pub enum RespError {
    /// The input data does not follow the RESP format.
    InvalidFormat,
    /// The input data is incomplete (e.g., missing CRLF or expected bulk data).
    Incomplete,
    /// An argument count or bulk length exceeds the configured limit.
    TooLarge(String),
    /// An underlying I/O error occurred.
    Io(std::io::Error),
}

impl std::fmt::Display for RespError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RespError::InvalidFormat => write!(f, "invalid RESP frame"),
            RespError::Incomplete => write!(f, "incomplete RESP frame"),
            RespError::TooLarge(message) => write!(f, "{message}"),
            RespError::Io(error) => write!(f, "RESP I/O error: {error}"),
        }
    }
}

impl std::error::Error for RespError {}

fn format_double(n: f64) -> String {
    if n.is_finite() && n.fract() == 0.0 {
        format!("{n:.1}")
    } else {
        n.to_string()
    }
}

fn line(out: &mut Vec<u8>, marker: u8, body: &str) {
    out.push(marker);
    out.extend_from_slice(body.as_bytes());
    out.extend_from_slice(b"\r\n");
}

/// Encodes a `redis::Value` into its RESP representation.
///
/// Mirrors the reply forms `redis::parse_redis_value` accepts so a bridge
/// client can parse replies back into values.
pub fn encode_value(value: &Value, out: &mut Vec<u8>) -> Result<(), RespError> {
    match value {
        Value::Nil => out.extend_from_slice(b"_\r\n"),
        Value::Int(n) => line(out, b':', &n.to_string()),
        Value::BulkString(bytes) => {
            line(out, b'$', &bytes.len().to_string());
            out.extend_from_slice(bytes);
            out.extend_from_slice(b"\r\n");
        }
        Value::Array(items) => {
            line(out, b'*', &items.len().to_string());
            for item in items {
                encode_value(item, out)?;
            }
        }
        Value::SimpleString(text) => line(out, b'+', text),
        Value::Okay => out.extend_from_slice(b"+OK\r\n"),
        Value::Map(pairs) => {
            line(out, b'%', &pairs.len().to_string());
            for (key, val) in pairs {
                encode_value(key, out)?;
                encode_value(val, out)?;
            }
        }
        Value::Attribute { data, attributes } => {
            line(out, b'|', &attributes.len().to_string());
            for (key, val) in attributes {
                encode_value(key, out)?;
                encode_value(val, out)?;
            }
            encode_value(data, out)?;
        }
        Value::Set(items) => {
            line(out, b'~', &items.len().to_string());
            for item in items {
                encode_value(item, out)?;
            }
        }
        Value::Double(n) => line(out, b',', &format_double(*n)),
        Value::Boolean(b) => out.extend_from_slice(if *b { b"#t\r\n" } else { b"#f\r\n" }),
        Value::VerbatimString { format, text } => {
            let tag = match format {
                redis::VerbatimFormat::Text => "txt",
                redis::VerbatimFormat::Markdown => "mkd",
                redis::VerbatimFormat::Unknown(other) => other.as_str(),
                _ => {
                    return Err(RespError::TooLarge(
                        "unsupported verbatim format".to_string(),
                    ))
                }
            };
            line(out, b'=', &(tag.len() + 1 + text.len()).to_string());
            out.extend_from_slice(tag.as_bytes());
            out.push(b':');
            out.extend_from_slice(text.as_bytes());
            out.extend_from_slice(b"\r\n");
        }
        Value::BigNumber(n) => line(out, b'(', &n.to_string()),
        Value::Push { kind, data } => {
            line(out, b'>', &(data.len() + 1).to_string());
            encode_value(&Value::BulkString(kind.to_string().into_bytes()), out)?;
            for item in data {
                encode_value(item, out)?;
            }
        }
        Value::ServerError(err) => {
            let mut text = err.code().to_string();
            if let Some(detail) = err.details() {
                text.push(' ');
                text.push_str(detail);
            }
            line(out, b'-', &text);
        }
        other => {
            return Err(RespError::TooLarge(format!(
                "unsupported RESP reply kind: {other:?}"
            )));
        }
    }
    Ok(())
}

/// Encodes a `redis::Value` into a fresh RESP buffer.
pub fn encode_to_vec(value: &Value) -> Result<Vec<u8>, RespError> {
    let mut out = Vec::new();
    encode_value(value, &mut out)?;
    Ok(out)
}

/// Encodes a command argument list as a RESP array of bulk strings.
pub fn encode_command(args: &[Vec<u8>]) -> Vec<u8> {
    let mut out = format!("*{}\r\n", args.len()).into_bytes();
    for arg in args {
        out.extend_from_slice(format!("${}\r\n", arg.len()).as_bytes());
        out.extend_from_slice(arg);
        out.extend_from_slice(b"\r\n");
    }
    out
}

/// Converts a `redis::Value` into its RESP byte representation.
///
/// Kept for existing callers; unsupported values become a RESP error frame
/// instead of a silent truncation.
pub fn value_to_resp(v: &Value) -> Vec<u8> {
    match encode_to_vec(v) {
        Ok(encoded) => encoded,
        Err(_) => b"-ERR Unsupported RESP type\r\n".to_vec(),
    }
}

/// A parsed command: its arguments and the number of bytes consumed.
pub type ParsedCommand = (Vec<Vec<u8>>, usize);

/// Parses a RESP command (Array of Bulk Strings) from a byte buffer using the
/// default bulk length limit.
pub fn parse_command(buffer: &[u8]) -> Result<Option<ParsedCommand>, RespError> {
    parse_command_with_limit(buffer, DEFAULT_MAX_BULK_LEN)
}

/// Parses a RESP command from a byte buffer with an explicit bulk length limit.
///
/// Returns `Ok(Some((args, consumed)))` if a full command was parsed and
/// `Ok(None)` when more bytes are needed. Lengths claimed in headers are never
/// used to allocate before those bytes are proven present in the buffer.
pub fn parse_command_with_limit(
    buffer: &[u8],
    max_bulk_len: usize,
) -> Result<Option<ParsedCommand>, RespError> {
    parse_command_impl(buffer, max_bulk_len, MAX_COMMAND_ARGS, MAX_HEADER_LINE)
}

fn parse_number_line(line: &str, marker: u8, max_digits: usize) -> Result<&[u8], RespError> {
    let bytes = line.as_bytes();
    if bytes.first() != Some(&marker) {
        return Err(RespError::InvalidFormat);
    }
    if bytes.len() < 3 || !line.ends_with("\r\n") {
        return Err(RespError::InvalidFormat);
    }
    let digits = &line[1..line.len() - 2];
    if digits.is_empty() || digits.len() > max_digits || !digits.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(RespError::InvalidFormat);
    }
    Ok(digits.as_bytes())
}

fn read_bounded_line(
    cursor: &mut Cursor<&[u8]>,
    max_header_line: usize,
) -> Result<Option<String>, RespError> {
    let mut line = String::new();
    let start = cursor.position();
    let read = cursor.read_line(&mut line).map_err(RespError::Io)?;
    if read == 0 {
        return Ok(None);
    }
    if line.len() > max_header_line {
        cursor.set_position(start);
        return Err(RespError::TooLarge(format!(
            "RESP header line exceeds {max_header_line} bytes"
        )));
    }
    Ok(Some(line))
}

fn parse_command_impl(
    buffer: &[u8],
    max_bulk_len: usize,
    max_args: usize,
    max_header_line: usize,
) -> Result<Option<ParsedCommand>, RespError> {
    let mut cursor = Cursor::new(buffer);

    let Some(line) = read_bounded_line(&mut cursor, max_header_line)? else {
        return Ok(None);
    };
    if !line.starts_with('*') {
        return Err(RespError::InvalidFormat);
    }
    let digits = parse_number_line(&line, b'*', 10)?;
    let count: usize = std::str::from_utf8(digits)
        .ok()
        .and_then(|s| s.parse().ok())
        .ok_or(RespError::InvalidFormat)?;
    if count == 0 {
        return Err(RespError::InvalidFormat);
    }
    if count > max_args {
        return Err(RespError::TooLarge(format!(
            "RESP command claims {count} arguments, limit is {max_args}"
        )));
    }

    let mut args: Vec<Vec<u8>> = Vec::new();
    for _ in 0..count {
        let Some(line) = read_bounded_line(&mut cursor, max_header_line)? else {
            return Ok(None);
        };
        if !line.starts_with('$') {
            return Err(RespError::InvalidFormat);
        }
        let digits = parse_number_line(&line, b'$', 20)?;
        let len: usize = std::str::from_utf8(digits)
            .ok()
            .and_then(|s| s.parse().ok())
            .ok_or(RespError::InvalidFormat)?;
        if len > max_bulk_len {
            return Err(RespError::TooLarge(format!(
                "RESP bulk string length {len} exceeds limit {max_bulk_len}"
            )));
        }

        let remaining = buffer.len().saturating_sub(cursor.position() as usize);
        let needed = match len.checked_add(2) {
            Some(n) => n,
            None => return Err(RespError::TooLarge("RESP length overflow".to_string())),
        };
        if remaining < needed {
            return Ok(None); // Incomplete bulk string; do not allocate yet.
        }

        let mut arg = vec![0u8; len];
        cursor.read_exact(&mut arg).map_err(RespError::Io)?;

        let mut crlf = [0u8; 2];
        cursor.read_exact(&mut crlf).map_err(RespError::Io)?;
        if &crlf != b"\r\n" {
            return Err(RespError::InvalidFormat);
        }

        args.push(arg);
    }

    Ok(Some((args, cursor.position() as usize)))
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
    fn oversized_bulk_claim_is_rejected_without_allocating() {
        let input = b"*1\r\n$9999999999\r\n";
        match parse_command(input) {
            Err(RespError::TooLarge(message)) => assert!(message.contains("9999999999")),
            other => panic!("expected TooLarge, got {other:?}"),
        }
    }

    #[test]
    fn huge_bulk_claim_inside_default_limit_is_incomplete_not_allocated() {
        // 40 MiB claim with no body: below the 64 MiB limit but absent from
        // the buffer, so parsing must report incomplete without preallocating.
        let input = b"*1\r\n$41943040\r\n";
        assert!(parse_command(input).unwrap().is_none());
    }

    #[test]
    fn argument_count_is_capped() {
        let input = format!("*{}\r\n", MAX_COMMAND_ARGS + 1);
        match parse_command(input.as_bytes()) {
            Err(RespError::TooLarge(message)) => assert!(message.contains("arguments")),
            other => panic!("expected TooLarge, got {other:?}"),
        }
    }

    #[test]
    fn negative_or_non_numeric_headers_are_invalid() {
        assert!(matches!(
            parse_command(b"*-1\r\n"),
            Err(RespError::InvalidFormat)
        ));
        assert!(matches!(
            parse_command(b"*1\r\n$-4\r\n"),
            Err(RespError::InvalidFormat)
        ));
        assert!(matches!(
            parse_command(b"*0\r\n"),
            Err(RespError::InvalidFormat)
        ));
        assert!(matches!(
            parse_command(b"*1\r\n$999999999999999999999999\r\n"),
            Err(RespError::InvalidFormat)
        ));
    }

    #[test]
    fn missing_crlf_after_bulk_is_invalid() {
        let input = b"*1\r\n$3\r\nGETXX";
        assert!(matches!(
            parse_command(input),
            Err(RespError::InvalidFormat)
        ));
    }

    #[test]
    fn truncated_frames_report_incomplete() {
        assert!(parse_command(b"*2\r\n$3\r\nGE").unwrap().is_none());
        assert!(parse_command(b"*2\r\n$3\r\nGET\r\n$4\r\n")
            .unwrap()
            .is_none());
    }

    #[test]
    fn encode_command_round_trips_through_parser() {
        let args = vec![
            b"SET".to_vec(),
            b"key".to_vec(),
            b"value with\r\nbytes".to_vec(),
        ];
        let encoded = encode_command(&args);
        let (parsed, consumed) = parse_command(&encoded).unwrap().unwrap();
        assert_eq!(parsed, args);
        assert_eq!(consumed, encoded.len());
    }

    #[test]
    fn encode_to_vec_supports_nested_arrays_and_errors() {
        let value = Value::Array(vec![
            Value::Nil,
            Value::BulkString(b"x".to_vec()),
            Value::Array(vec![Value::SimpleString("s".to_string())]),
        ]);
        let encoded = encode_to_vec(&value).unwrap();
        assert_eq!(encoded, b"*3\r\n_\r\n$1\r\nx\r\n*1\r\n+s\r\n");
    }
}
