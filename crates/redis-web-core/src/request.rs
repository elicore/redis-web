use crate::format::{
    content_type_for_extension, is_valid_content_type_override, is_valid_jsonp_callback,
    select_jsonp_callback, OutputFormat,
};
use crate::interfaces::{ExecutableCommand, ParseRequestInput, RequestParser};

#[derive(Debug, Clone)]
pub struct ParsedRequest {
    pub command: ExecutableCommand,
    pub output_format: OutputFormat,
    pub jsonp_callback: Option<String>,
    pub content_type_override: Option<String>,
    pub extension_content_type: Option<&'static str>,
    pub etag_enabled: bool,
}

#[derive(Debug)]
pub enum RequestParseError {
    EmptyCommand,
    InvalidDatabaseIndex,
    MissingCommandAfterDatabasePrefix,
    InvalidCommand(String),
    InvalidJsonpCallback,
    InvalidContentType,
}

/// Default parser that implements Webdis URL and output-format semantics.
#[derive(Default)]
pub struct WebdisRequestParser;

impl RequestParser for WebdisRequestParser {
    fn parse(&self, input: ParseRequestInput<'_>) -> Result<ParsedRequest, RequestParseError> {
        parse_http_request(input)
    }
}

fn parse_http_request(input: ParseRequestInput<'_>) -> Result<ParsedRequest, RequestParseError> {
    let parts: Vec<&str> = input.command_path.split('/').collect();
    if parts.is_empty() {
        return Err(RequestParseError::EmptyCommand);
    }

    fn is_decimal_segment(segment: &str) -> bool {
        !segment.is_empty() && segment.bytes().all(|b| b.is_ascii_digit())
    }

    let mut target_database = input.default_database;
    let mut command_segment_index = 0usize;
    if is_decimal_segment(parts[0]) {
        target_database = parts[0]
            .parse::<u8>()
            .map_err(|_| RequestParseError::InvalidDatabaseIndex)?;

        if parts.len() < 2 || parts[1].is_empty() {
            return Err(RequestParseError::MissingCommandAfterDatabasePrefix);
        }

        command_segment_index = 1;
    }

    let mut raw_cmd_name = parts[command_segment_index].to_string();
    let mut raw_args: Vec<String> = parts[command_segment_index + 1..]
        .iter()
        .map(|segment| segment.to_string())
        .collect();

    let mut extension: Option<String> = None;
    if let Some(last_arg) = raw_args.last_mut() {
        if let Some(idx) = last_arg.rfind('.') {
            let candidate = last_arg[idx + 1..].to_ascii_lowercase();
            let known = OutputFormat::from_extension(candidate.as_str()).is_some()
                || content_type_for_extension(candidate.as_str()).is_some();
            if known {
                extension = Some(candidate);
                last_arg.truncate(idx);
            }
        }
    } else if let Some(idx) = raw_cmd_name.rfind('.') {
        let candidate = raw_cmd_name[idx + 1..].to_ascii_lowercase();
        let known = OutputFormat::from_extension(candidate.as_str()).is_some()
            || content_type_for_extension(candidate.as_str()).is_some();
        if known {
            extension = Some(candidate);
            raw_cmd_name.truncate(idx);
        }
    }

    let command_name = percent_decode_segment_lossy(&raw_cmd_name);
    let mut args: Vec<Vec<u8>> = raw_args
        .into_iter()
        .map(|segment| percent_decode_segment_lossy(&segment).into_bytes())
        .collect();
    if let Some(body) = input.body.filter(|body| !body.is_empty()) {
        args.push(body.to_vec());
    }

    let command = ExecutableCommand::from_name_and_args(target_database, command_name, args)
        .map_err(|_| RequestParseError::EmptyCommand)?;

    let mut output_format = OutputFormat::Json;
    if let Some(ext) = extension.as_deref() {
        if let Some(format) = OutputFormat::from_extension(ext) {
            output_format = format;
        }
    }

    let jsonp_callback = if output_format == OutputFormat::Json {
        match select_jsonp_callback(input.params) {
            Some(cb) => {
                if !is_valid_jsonp_callback(cb) {
                    return Err(RequestParseError::InvalidJsonpCallback);
                }
                Some(cb.to_string())
            }
            None => None,
        }
    } else {
        None
    };

    let content_type_override = match input
        .params
        .get("type")
        .and_then(|value| (!value.is_empty()).then_some(value))
    {
        Some(value) => {
            if !is_valid_content_type_override(value) {
                return Err(RequestParseError::InvalidContentType);
            }
            Some(value.clone())
        }
        None => None,
    };
    let extension_content_type = extension
        .as_deref()
        .and_then(|ext| content_type_for_extension(ext));

    Ok(ParsedRequest {
        command,
        output_format,
        jsonp_callback,
        content_type_override,
        extension_content_type,
        etag_enabled: input.etag_enabled,
    })
}

/// Percent-decodes a single URL path segment while preserving slash splitting.
fn percent_decode_segment_lossy(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut output: Vec<u8> = Vec::with_capacity(bytes.len());

    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hi = bytes[index + 1] as char;
            let lo = bytes[index + 2] as char;
            if let (Some(hi), Some(lo)) = (hi.to_digit(16), lo.to_digit(16)) {
                output.push(((hi << 4) | lo) as u8);
                index += 3;
                continue;
            }
        }

        output.push(bytes[index]);
        index += 1;
    }

    String::from_utf8_lossy(&output).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interfaces::ParseRequestInput;
    use std::collections::HashMap;

    #[test]
    fn parser_rejects_empty_command() {
        let params = HashMap::new();
        for command_path in ["", "/"] {
            let err = parse_http_request(ParseRequestInput {
                command_path,
                params: &params,
                default_database: 0,
                body: None,
                etag_enabled: true,
            })
            .expect_err("empty command should fail");
            assert!(
                matches!(err, RequestParseError::EmptyCommand),
                "path {command_path:?} produced {err:?}"
            );
        }
    }

    #[test]
    fn parser_supports_db_prefix_and_suffix() {
        let params = HashMap::new();
        let parsed = parse_http_request(ParseRequestInput {
            command_path: "7/GET/key.raw",
            params: &params,
            default_database: 0,
            body: None,
            etag_enabled: true,
        })
        .unwrap();

        assert_eq!(parsed.command.target_database, 7);
        assert_eq!(parsed.command.command_name, "GET");
        assert_eq!(parsed.command.args, vec![b"key".to_vec()]);
        assert_eq!(parsed.output_format, OutputFormat::Raw);
        assert!(parsed.extension_content_type.is_some());
    }

    #[test]
    fn parser_decodes_percent_escapes_per_segment() {
        let params = HashMap::new();
        let parsed = parse_http_request(ParseRequestInput {
            command_path: "GET/a%2Fb%2Eraw",
            params: &params,
            default_database: 0,
            body: None,
            etag_enabled: true,
        })
        .unwrap();

        assert_eq!(parsed.command.command_name, "GET");
        assert_eq!(parsed.command.args, vec![b"a/b.raw".to_vec()]);
        assert_eq!(parsed.output_format, OutputFormat::Json);
    }

    #[test]
    fn parser_rejects_invalid_database_index() {
        let params = HashMap::new();
        let err = parse_http_request(ParseRequestInput {
            command_path: "9999/GET/key",
            params: &params,
            default_database: 0,
            body: None,
            etag_enabled: true,
        })
        .expect_err("invalid DB prefix should fail");

        assert!(matches!(err, RequestParseError::InvalidDatabaseIndex));
    }

    #[test]
    fn parser_rejects_db_prefix_without_command() {
        let params = HashMap::new();
        let err = parse_http_request(ParseRequestInput {
            command_path: "7",
            params: &params,
            default_database: 0,
            body: None,
            etag_enabled: true,
        })
        .expect_err("db prefix without command should fail");

        assert!(matches!(
            err,
            RequestParseError::MissingCommandAfterDatabasePrefix
        ));
    }

    #[test]
    fn parser_treats_msgpack_suffix_as_plain_path_text() {
        let params = HashMap::new();
        let parsed = parse_http_request(ParseRequestInput {
            command_path: "GET/key.msgpack",
            params: &params,
            default_database: 0,
            body: None,
            etag_enabled: true,
        })
        .expect("msgpack suffix should not change parsing");

        assert_eq!(parsed.command.command_name, "GET");
        assert_eq!(parsed.command.args, vec![b"key.msgpack".to_vec()]);
        assert_eq!(parsed.output_format, OutputFormat::Json);
    }

    #[test]
    fn parser_rejects_invalid_jsonp_callback() {
        let mut params = HashMap::new();
        params.insert("jsonp".to_string(), "alert(1)".to_string());

        let err = parse_http_request(ParseRequestInput {
            command_path: "GET/key",
            params: &params,
            default_database: 0,
            body: None,
            etag_enabled: true,
        })
        .expect_err("invalid jsonp callback should fail");

        assert!(matches!(err, RequestParseError::InvalidJsonpCallback));
    }

    #[test]
    fn parser_rejects_unsafe_content_type_override() {
        for value in ["text/html", "application/pdf\r\nX-Evil: 1"] {
            let mut params = HashMap::new();
            params.insert("type".to_string(), value.to_string());

            let err = parse_http_request(ParseRequestInput {
                command_path: "GET/key",
                params: &params,
                default_database: 0,
                body: None,
                etag_enabled: true,
            })
            .expect_err("unsafe type override should fail");

            assert!(matches!(err, RequestParseError::InvalidContentType));
        }
    }

    #[test]
    fn parser_accepts_allowlisted_content_type_override() {
        let mut params = HashMap::new();
        params.insert("type".to_string(), "application/pdf".to_string());

        let parsed = parse_http_request(ParseRequestInput {
            command_path: "GET/key",
            params: &params,
            default_database: 0,
            body: None,
            etag_enabled: true,
        })
        .expect("allowlisted content type should parse");

        assert_eq!(
            parsed.content_type_override.as_deref(),
            Some("application/pdf")
        );
    }

    #[test]
    fn parser_disables_jsonp_for_raw_output() {
        let mut params = HashMap::new();
        params.insert("jsonp".to_string(), "cb".to_string());

        let parsed = parse_http_request(ParseRequestInput {
            command_path: "GET/key.raw",
            params: &params,
            default_database: 0,
            body: None,
            etag_enabled: true,
        })
        .expect("raw request should parse");

        assert_eq!(parsed.output_format, OutputFormat::Raw);
        assert!(parsed.jsonp_callback.is_none());
    }

    #[test]
    fn parser_appends_non_empty_body_as_last_argument() {
        let params = HashMap::new();
        let parsed = parse_http_request(ParseRequestInput {
            command_path: "SET/key",
            params: &params,
            default_database: 0,
            body: Some(b"value"),
            etag_enabled: false,
        })
        .expect("body-backed request should parse");

        assert_eq!(
            parsed.command.args,
            vec![b"key".to_vec(), b"value".to_vec()]
        );
    }
}
